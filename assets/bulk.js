// An action on all the jobs of the list: their ids once, their number to confirm, then portions one
// after another. It lives in the bar of Select (#bulk-all), in the place of the form of the selected
// jobs. What it holds is in this script only: with the page closed no further portion is sent, and
// what was done stays.
(() => {
  const byId = (id) => document.getElementById(id);
  const number = (n) => n.toLocaleString("en");
  const jobs = (n) => `${number(n)} ${n === 1 ? "job" : "jobs"}`;
  // Of a portion: a connection that hangs must not hold Stop
  const ANSWER_MS = 30_000;
  const NO_ANSWER = "No answer from the server.";
  const WRONG = "Something went wrong, see the logs.";
  const EXPIRED = "You are logged out: log in again in another tab, then continue here.";

  // The filter as its fields are now: the list may still be waiting for the search
  const fields = () => new URLSearchParams(new FormData(byId("q")?.form));
  const filterOf = (query) => ["status", "source", "q"].map((name) => query.get(name)?.trim()).join("\n");
  const sameList = () => filterOf(fields()) === filterOf(now.query);

  // What goes on, or null. The bar is drawn from it, as htmx may swap the bar at any time: the answer
  // of a search comes after the click too. `step`: finding, refused, found, running, stopping,
  // paused or finished.
  let now = null;
  const leaving = (event) => event.preventDefault();

  // While portions are sent, or left to send, the rest of the page is off, whatever is in it
  const turnOn = () => {
    for (const element of document.querySelectorAll("[inert]")) element.inert = false;
  };
  const turnOff = (bar) => {
    turnOn();
    for (let at = bar; at !== document.body; at = at.parentElement) {
      for (const element of at.parentElement.children) element.inert = element !== at;
    }
  };

  // The checkboxes of the rows follow the bar: checked are those of `ids`, not the jobs that came
  // to the list later. `data-held`: enabled without it
  const holdRows = (ids) => {
    for (const box of document.querySelectorAll('#jobs input[name="id"]:is(:enabled, [data-held])')) {
      box.dataset.held = "";
      box.disabled = true;
      box.checked = ids.has(Number(box.value));
    }
  };
  const freeRows = () => {
    for (const box of document.querySelectorAll("#jobs input[data-held]")) {
      delete box.dataset.held;
      box.disabled = false;
    }
    window.irisqo.unpick();
  };

  const drop = () => {
    now?.finding.abort();
    now = null;
    removeEventListener("beforeunload", leaving);
    turnOn();
    freeRows();
    if (byId("bulk")) byId("bulk").hidden = false;
    if (!byId("bulk-all")) return;
    byId("bulk-all").hidden = true;
    byId("bulk-all-text").textContent = "";
  };

  const paint = () => {
    const bar = byId("bulk-all");
    // another list, or Back to a page without it
    if (!bar || !sameList()) return drop();
    const { step, text, failed, offers, at } = now;
    const running = step === "running" || step === "stopping";
    // a pause keeps what is left, and the page off: only Continue or Done go on from it
    const holding = running || step === "paused";
    const choosing = step === "finding" || step === "refused" || step === "found";
    // the page asks before it is left; added twice, it is one
    (running ? addEventListener : removeEventListener)("beforeunload", leaving);
    byId("bulk").hidden = true;
    bar.hidden = false;
    bar.setAttribute("aria-busy", String(step === "finding" || running));
    byId("bulk-all-busy").hidden = step !== "finding";
    // the same text again would be read out
    const said = byId("bulk-all-text");
    if (said.textContent !== text) said.textContent = text;
    said.classList.toggle("error", failed);
    const progress = byId("bulk-all-progress");
    const count = byId("bulk-all-count");
    progress.hidden = count.hidden = !running;
    if (running) {
      const total = now.offer.all.length;
      progress.max = total;
      progress.value = at;
      count.textContent = `${number(at)} of ${number(total)}`;
    }
    const shown = { clear: choosing, stop: running, done: step === "paused" || step === "finished", continue: step === "paused" };
    for (const button of bar.querySelectorAll("button")) {
      const name = button.dataset.all;
      button.hidden = !(shown[name] ?? choosing);
      if (!(name in shown)) button.disabled = !(step === "found" && offers.get(name)?.all.length);
    }
    const stop = bar.querySelector('[data-all="stop"]');
    stop.disabled = step === "stopping";
    stop.textContent = step === "stopping" ? "Stopping…" : "Stop";
    holdRows(step === "found" || holding ? now.ids : new Set());
    if (holding) turnOff(bar);
    else turnOn();
    // the button that had the focus is gone or hidden; a field that has it keeps it
    if (document.activeElement.matches("body, [hidden] *")) {
      const next = { running: "stop", paused: "continue", finished: "done" }[step] ?? "clear";
      bar.querySelector(`[data-all="${next}"]`).focus();
    }
  };
  const go = (step, text, { failed = false } = {}) => {
    Object.assign(now, { step, text, failed });
    paint();
  };

  // `sure`: the server did nothing.
  const failure = (message, { sure }) => Object.assign(new Error(message), { sure });
  // The JSON of an answer, or an error with what to say
  const ask = async (url, options) => {
    let answer;
    try {
      answer = await fetch(url, options);
      if (answer.ok && !answer.redirected) return await answer.json();
    } catch {
      throw failure(NO_ANSWER, { sure: false });
    }
    if (answer.redirected) throw failure(EXPIRED, { sure: true });
    // a proxy answers 502 to 504 when it gave up waiting; irisqo its 500 also when the database
    // did the work and the connection broke before it said so
    if (answer.status > 500) throw failure(NO_ANSWER, { sure: false });
    const plain = answer.headers.get("content-type")?.startsWith("text/plain");
    const said = plain && (await answer.text().catch(() => ""));
    throw failure(said || WRONG, { sure: answer.status < 500 });
  };

  const idsOf = (pairs) => new Set(pairs.map(([id]) => id));

  const find = async () => {
    const query = fields();
    const mine = { query, finding: new AbortController(), offers: new Map() };
    now = mine;
    // what an action on the selected jobs said before
    document.querySelector("#jobs-live > .alert")?.remove();
    go("finding", "Finding all matching jobs…");
    let found;
    try {
      found = await ask(`/ui/bulk/ids?${query}`, { signal: mine.finding.signal });
    } catch (error) {
      if (now === mine) go("refused", error.message, { failed: true });
      return;
    }
    if (now !== mine) return;
    mine.portion = found.portion;
    mine.about = found.filter;
    for (const offer of found.actions) {
      mine.offers.set(offer.action, { ...offer, all: offer.takes_runs ? [...found.jobs, ...found.runs] : found.jobs });
    }
    // selected are the jobs that some action takes; an action that takes none says why
    const offers = [...mine.offers.values()];
    mine.ids = idsOf(offers.flatMap(({ all }) => all));
    const why = offers.filter(({ all, left_out }) => !all.length && left_out).map(({ left_out }) => left_out);
    const n = mine.ids.size;
    let said = found.runs.length ? "Nothing to do." : "No jobs match.";
    if (n) said = `All ${number(n)} matching selected${why.length ? "." : ""}`;
    go("found", [said, ...why].join(" "));
  };

  const start = async (offer, label) => {
    const mine = now;
    const { action, question, all, effect, left_out } = offer;
    const text = [question.replace("{jobs}", jobs(all.length)), mine.about, effect, left_out].filter(Boolean).join("\n");
    if (!(await window.irisqo.confirmed(text, { label, danger: action === "cancel" }))) return;
    if (now !== mine || mine.step !== "found") return;
    const left = [];
    for (let i = 0; i < all.length; i += mine.portion) left.push(all.slice(i, i + mine.portion));
    Object.assign(mine, { offer, ids: idsOf(all), left, at: 0, done: 0, unsure: false });
    send();
  };

  const send = async () => {
    const mine = now;
    const { offer, left } = mine;
    const total = offer.all.length;
    const status = mine.query.get("status");
    let failed = "";
    go("running", `${offer.doing}. Keep this tab open.`);
    while (left.length && !failed && now === mine && mine.step === "running") {
      const portion = left.shift();
      try {
        const answer = await ask(`/ui/bulk/${offer.action}/ids`, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ status, jobs: portion }),
          signal: AbortSignal.timeout(ANSWER_MS),
        });
        mine.done += answer.done;
        if (answer.stopped) {
          failed = WRONG;
          // the job it stopped at may be done: as with a 500
          mine.unsure = true;
        }
      } catch (error) {
        failed = error.message;
        mine.unsure ||= !error.sure;
      }
      // again after the others: a job locked for long holds only its own portion. What was done of it
      // is skipped then
      if (failed) left.push(portion);
      else mine.at += portion.length;
      if (now === mine) paint();
    }
    if (now !== mine) return;
    // all of them confirmed: nothing is left to doubt
    const unsure = mine.unsure && mine.done < total;
    const atLeast = unsure ? "At least " : "";
    if (left.length) {
      const said = `${failed || "Stopped."} ${atLeast}${number(mine.done)} of ${jobs(total)} ${offer.did}.`;
      return go("paused", said, { failed: Boolean(failed) });
    }
    const skipped = total - mine.done;
    const rest = unsure ? " Some results could not be confirmed." : skipped ? ` ${number(skipped)} skipped.` : "";
    go("finished", `${atLeast}${jobs(mine.done)} ${offer.did}.${rest}`);
  };

  const steps = {
    clear: () => {
      drop();
      byId("all-matching")?.focus();
    },
    stop: () => go("stopping", now.text),
    continue: send,
    // the list as it is now, without what a former action said
    done: () => location.replace(`/ui/jobs?${now.query}`),
  };

  document.addEventListener("click", (event) => {
    if (event.target.closest("#all-matching")) return find();
    const button = event.target.closest("#bulk-all [data-all]");
    if (!button || !now) return;
    const name = button.dataset.all;
    if (steps[name]) steps[name]();
    else start(now.offers.get(name), button.textContent);
  });
  document.addEventListener("keydown", (event) => {
    if (event.key === "Escape" && now?.step === "running") steps.stop();
  });
  // another filter: its jobs are others
  for (const name of ["input", "change"]) {
    document.addEventListener(name, (event) => {
      if (now && event.target.matches("#q, #source-filter") && !sameList()) drop();
    });
  }
  // after ui.js, which counts the checkboxes
  document.addEventListener("htmx:after:swap", (event) => {
    if (now && event.detail.ctx.swap !== "none") paint();
  });
})();
