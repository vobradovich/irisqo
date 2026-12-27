// Small behaviours of the UI. One listener each on the document, so they serve the parts
// that htmx swaps in too.
(() => {
  // Select on the jobs list: the checkboxes of the page, their number, the actions on them
  const boxes = () => [...document.querySelectorAll('#jobs input[name="id"]:enabled')];
  const picked = () => boxes().filter((box) => box.checked).length;
  const count = () => {
    const all = document.getElementById("pick-all");
    if (!all) return;
    const total = boxes().length;
    const n = picked();
    all.disabled = total === 0;
    all.checked = n > 0 && n === total;
    all.indeterminate = n > 0 && n < total;
    document.getElementById("picked").textContent = `${n} selected`;
    for (const button of all.form.querySelectorAll("fieldset button")) button.disabled = n === 0;
  };
  document.addEventListener("change", (event) => {
    if (event.target.id === "pick-all") for (const box of boxes()) box.checked = event.target.checked;
    if (event.target.matches('#pick-all, #jobs input[name="id"]')) count();
  });
  const unpick = () => {
    document.getElementById("bulk")?.reset();
    count();
  };
  // another list drops the selection: the morph gives a checkbox to another job with its mark
  document.addEventListener("htmx:after:swap", (event) => {
    // a failed request ends here too: the list is as it was, so is its selection
    if (event.detail.ctx.swap === "none") return;
    unpick();
  });
  // also a page the browser kept, with its checkboxes
  addEventListener("pageshow", count);

  // A click on a job row opens its history, as its summary would (the summary lies under the
  // row); in Select it picks the job. Links and buttons keep their own click; selecting text opens nothing.
  document.addEventListener("click", (event) => {
    const row = event.target.closest(".job-row");
    if (!row || event.target.closest("a, button")) return;
    if (!getSelection().isCollapsed) return;
    const box = row.parentElement.querySelector('input[name="id"]');
    if (box) return box.click();
    const details = row.nextElementSibling;
    if (details instanceof HTMLDetailsElement) details.open = !details.open;
  });

  // "the selected jobs" in the question of an action on them, with their number
  const counted = (question) => {
    const n = picked();
    return question.replace("the selected jobs", n === 1 ? "the selected job" : `the ${n} selected jobs`);
  };

  // The dialog of the page: true when its button is pressed, not by Escape or Back
  const confirmed = (text, { label, danger }) =>
    new Promise((resolve) => {
      const dialog = document.getElementById("confirm");
      dialog.querySelector("#confirm-text").textContent = text;
      const ok = dialog.querySelector('button[value="ok"]');
      ok.textContent = label;
      ok.classList.toggle("danger", danger);
      dialog.returnValue = "";
      dialog.addEventListener("close", () => resolve(dialog.returnValue === "ok"), { once: true });
      dialog.showModal();
    });
  // for bulk.js
  window.irisqo = { confirmed, unpick };

  // hx-confirm asks in the dialog of the page, in the look of the UI, instead of window.confirm.
  // Its button says what the submit button of the form says, red for a destructive one (.danger);
  // Escape or Back drops the request.
  document.addEventListener("htmx:confirm", (event) => {
    event.preventDefault();
    const { ctx, issueRequest, dropRequest } = event.detail;
    const text = ctx.sourceElement?.closest?.("#bulk") ? counted(ctx.confirm) : ctx.confirm;
    const asked = ctx.sourceElement?.querySelector?.('[type="submit"]') ?? ctx.sourceElement;
    // an icon button names its action in its title
    const label = asked?.textContent?.trim() || asked?.title || "Confirm";
    const danger = asked?.classList?.contains("danger") ?? false;
    confirmed(text, { label, danger }).then((yes) => (yes ? issueRequest() : dropRequest()));
  });

  // The page runs scripts: what only a page without them needs is hidden (.no-js-only)
  document.documentElement.classList.add("js");

  // A request that failed says so: nothing of its answer is swapped in. The failure of an action
  // stays until the next one, not until the next poll; the failure of a poll until one succeeds.
  const polls = (element) => element?.matches?.('[hx-trigger^="every"]') ?? false;
  let ofPoll = false;
  let justFailed = false;
  const fail = (ctx, text) => {
    // looked up each time: Back swaps the whole body
    const failure = document.getElementById("failure");
    const poll = polls(ctx.sourceElement);
    if (poll && !failure.hidden && !ofPoll) return;
    ofPoll = poll;
    // a link that waited for the action starts in this same task: it must not clear the message
    justFailed = !poll;
    setTimeout(() => (justFailed = false));
    const shown = poll ? "Updates fail: the page may be out of date." : text;
    // the same text again would be read out at every poll
    if (failure.textContent !== shown) failure.textContent = shown;
    failure.hidden = false;
    // the history of a row is asked for once
    const loading = ctx.sourceElement?.matches?.("details") && ctx.sourceElement.querySelector(".history > .hint");
    if (loading) loading.textContent = "Not loaded: reload the page.";
  };
  const clear = () => {
    const failure = document.getElementById("failure");
    failure.hidden = true;
    failure.textContent = "";
  };
  // Polling (hx-trigger="every …") skips its turns while the tab is hidden: no queries for a page
  // nobody sees. The next turn after the tab shows again brings it up to date.
  document.addEventListener("htmx:before:request", (event) => {
    if (polls(event.detail.ctx.sourceElement)) {
      if (document.hidden) event.preventDefault();
    } else if (!justFailed) clear();
  });
  document.addEventListener("htmx:after:request", (event) => {
    if (ofPoll && event.detail.ctx.response.status < 400) clear();
  });
  document.addEventListener("htmx:response:error", (event) => {
    const { ctx } = event.detail;
    // a page or a form explains itself (409, 422) and is swapped in; a plain text has no place there
    const plain = ctx.response.headers.get("content-type")?.startsWith("text/plain");
    if (!plain && ctx.response.status < 500) return;
    ctx.hx.reswap = "none";
    fail(ctx, (plain && ctx.text) || "Something went wrong, see the logs.");
  });
  document.addEventListener("htmx:error", (event) => {
    const { ctx } = event.detail;
    // an error of a script, not of the network
    if (!ctx?.request || ctx.text !== undefined) return;
    const done = ctx.request.method === "GET" ? "" : " The action may have been done: check before you repeat it.";
    fail(ctx, `No answer from the server.${done}`);
  });
})();
