//! An action on all the jobs of a list, not only on those of a page. `bulk.js` asks for their ids
//! once, shows their number, then posts them in portions, one after another: the server keeps no
//! state of it. JSON, as the script needs numbers, not a page.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, RawQuery, State},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};

use super::{
    jobs::{BulkAction, ListParams, act_on},
    not_found, refused, server_error,
};
use crate::{
    db::{
        jobqueue::{self, Seen},
        jobview::{self, ALL_MAX, AllJobs, FoundJob, JobStatus, SourceFilter, StatusFilter},
    },
    models::AppState,
};

/// The most jobs of one request: Cancel takes them one by one, and Stop waits for its end.
const PORTION: usize = 200;

/// `[id, attempt]`
type Pair = (i64, i32);

#[derive(Serialize)]
struct Ids {
    jobs: Vec<Pair>,
    /// The jobs of schedules, apart: not every action takes them.
    runs: Vec<Pair>,
    portion: usize,
    /// As the user reads it: `Status Failed · Search shop.test`.
    filter: String,
    actions: Vec<Offer>,
}

#[derive(Serialize)]
struct Offer {
    action: &'static str,
    /// Its `{jobs}` is their number.
    question: &'static str,
    doing: &'static str,
    did: &'static str,
    takes_runs: bool,
    effect: &'static str,
    /// How many jobs of schedules it leaves out, and why.
    left_out: Option<String>,
}

/// Why the action leaves out the jobs of schedules, where it would change what a schedule does;
/// `None`: it takes them. Cancelled runs were cancelled by the schedule itself, by a pause or a new
/// declaration: a retry would send them.
fn leaves_out_runs(action: BulkAction, status: StatusFilter) -> Option<&'static str> {
    match action {
        BulkAction::Run => None,
        BulkAction::Retry if status == StatusFilter::Only(JobStatus::Failed) => None,
        BulkAction::Retry => Some("a retry may start a stopped schedule again."),
        BulkAction::Cancel => Some("a schedule stops when its run is cancelled. Pause it instead."),
    }
}

fn offer(action: BulkAction, status: StatusFilter, runs: usize) -> Offer {
    const RUN_NOW: &str = "They run now, as fast as the workers can: only flow control limits how many reach a target at once.";
    let (question, doing, effect) = match action {
        BulkAction::Run => ("Run {jobs} now?", "Queuing to run now", RUN_NOW),
        BulkAction::Retry => ("Retry {jobs}?", "Queuing again", RUN_NOW),
        BulkAction::Cancel => (
            "Cancel {jobs}?",
            "Cancelling",
            "They will not run. Those already running go on. A job with a callback sends it.",
        ),
    };
    let why = leaves_out_runs(action, status);
    let left_out = why.and_then(|why| match runs {
        0 => None,
        1 => Some(format!("1 job of a schedule is left out: {why}")),
        n => Some(format!("{n} jobs of schedules are left out: {why}")),
    });
    Offer {
        action: action.as_str(),
        question,
        doing,
        did: action.did(),
        takes_runs: why.is_none(),
        effect,
        left_out,
    }
}

/// Every job of the list, by the query of its page.
pub async fn ids(State(state): State<Arc<AppState>>, RawQuery(query): RawQuery) -> Response {
    let params = ListParams::parse(query.as_deref());
    let actions = BulkAction::offered_on_all(params.status);
    if actions.is_empty() {
        return refused("Pick a status first: no action applies to all of these jobs.");
    }
    if params.search_ignored() {
        return refused("The search is too short: at least 3 characters, or a job id.");
    }
    let found = jobview::all(&state.pool, params.status, params.source, params.search()).await;
    let found = match found {
        Ok(AllJobs::Found(found)) => found,
        Ok(AllJobs::TooMany) => {
            return refused(format!(
                "More than {ALL_MAX} jobs match: narrow the list by the source or a search."
            ));
        }
        Ok(AllJobs::PastDeadline) => {
            return refused("Finding the jobs took too long: narrow the list by the source.");
        }
        Ok(AllJobs::Busy) => {
            return refused(
                "Another search of all the jobs is running: try again in a few seconds.",
            );
        }
        Err(err) => return server_error(&err),
    };
    let (runs, jobs): (Vec<FoundJob>, Vec<FoundJob>) = found.into_iter().partition(|j| j.is_run);
    let pairs = |jobs: Vec<FoundJob>| jobs.iter().map(|j| (j.id, j.attempt)).collect();
    let mut filter = format!("Status {}", params.status.label());
    if params.source != SourceFilter::Any {
        filter += &format!(" · Source {}", params.source.label());
    }
    if !params.q.is_empty() {
        filter += &format!(" · Search {}", params.q);
    }
    Json(Ids {
        actions: actions
            .into_iter()
            .map(|action| offer(action, params.status, runs.len()))
            .collect(),
        jobs: pairs(jobs),
        runs: pairs(runs),
        portion: PORTION,
        filter,
    })
    .into_response()
}

#[derive(Deserialize)]
pub struct Portion {
    /// The status of the list the jobs were found in.
    status: String,
    jobs: Vec<Pair>,
}

/// An action on some of the jobs that [`ids`] gave. A job that went on to another state or attempt
/// meanwhile is skipped, so the same portion may be sent twice.
pub async fn portion(
    State(state): State<Arc<AppState>>,
    Path(action): Path<String>,
    Json(Portion { status, jobs }): Json<Portion>,
) -> Response {
    let Some(action) = BulkAction::parse(&action) else {
        return not_found(&state, format!("Action {action}"));
    };
    let status = match StatusFilter::parse(&status) {
        Some(status) if BulkAction::offered_on_all(status).contains(&action) => status,
        _ => return refused("The action does not apply to all the jobs of this status."),
    };
    if jobs.len() > PORTION {
        return refused(format!("At most {PORTION} jobs at once."));
    }
    let retried: &[JobStatus] = match &status {
        StatusFilter::Only(status) => std::slice::from_ref(status),
        StatusFilter::Active | StatusFilter::All => &[],
    };
    let acted = async {
        let mut jobs: Vec<Seen> = jobs
            .into_iter()
            .map(|(id, attempt)| Seen {
                id,
                attempt: Some(attempt),
            })
            .collect();
        if leaves_out_runs(action, status).is_some() {
            jobs = jobqueue::without_runs(&state.pool, jobs).await?;
        }
        act_on(&state, action, &jobs, retried).await
    };
    match acted.await {
        Ok(acted) => Json(acted).into_response(),
        Err(err) => server_error(&err),
    }
}
