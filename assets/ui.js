// Small behaviours of the UI. One listener each on the document, so they serve the parts
// that htmx swaps in too.
(() => {
  // Select on the jobs list: the checkboxes of the page, their number, the actions on them
  const boxes = () => [...document.querySelectorAll('#jobs input[name="id"]:enabled')];
  const picked = () => boxes().filter((box) => box.checked).length;
  const count = () => {
    const bar = document.getElementById("bulk");
    const all = document.getElementById("pick-all");
    if (!bar || !all) return;
    const total = boxes().length;
    const n = picked();
    all.disabled = total === 0;
    all.checked = n > 0 && n === total;
    all.indeterminate = n > 0 && n < total;
    document.getElementById("picked").textContent = `${n} selected`;
    for (const button of bar.querySelectorAll("button")) button.disabled = n === 0;
  };
  document.addEventListener("change", (event) => {
    if (event.target.id === "pick-all") for (const box of boxes()) box.checked = event.target.checked;
    if (event.target.matches('#pick-all, #jobs input[name="id"]')) count();
  });
  // another list drops the selection: the morph gives a checkbox to another job with its mark
  document.addEventListener("htmx:after:swap", () => {
    document.getElementById("bulk")?.reset();
    count();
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

  // hx-confirm asks in the dialog of the page, in the look of the UI, instead of window.confirm.
  // Its button says what the submit button of the form says, red for a destructive one (.danger);
  // Escape or Back drops the request.
  document.addEventListener("htmx:confirm", (event) => {
    const dialog = document.getElementById("confirm");
    if (!(dialog instanceof HTMLDialogElement)) return;
    event.preventDefault();
    const { ctx, issueRequest, dropRequest } = event.detail;
    dialog.querySelector("#confirm-text").textContent = ctx.sourceElement?.closest?.("#bulk") ? counted(ctx.confirm) : ctx.confirm;
    const asked = ctx.sourceElement?.querySelector?.('[type="submit"]') ?? ctx.sourceElement;
    const ok = dialog.querySelector('button[value="ok"]');
    // an icon button names its action in its title
    ok.textContent = asked?.textContent?.trim() || asked?.title || "Confirm";
    ok.classList.toggle("danger", asked?.classList?.contains("danger") ?? false);
    dialog.returnValue = "";
    dialog.addEventListener("close", () => (dialog.returnValue === "ok" ? issueRequest() : dropRequest()), { once: true });
    dialog.showModal();
  });

  // The page runs scripts: what only a page without them needs is hidden (.no-js-only)
  document.documentElement.classList.add("js");

  // Polling (hx-trigger="every …") skips its turns while the tab is hidden: no queries for a page
  // nobody sees. The next turn after the tab shows again brings it up to date.
  document.addEventListener("htmx:before:request", (event) => {
    if (document.hidden && event.target.matches?.('[hx-trigger^="every"]')) event.preventDefault();
  });
})();
