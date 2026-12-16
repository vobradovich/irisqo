// Small behaviours of the UI. One listener each on the document, so they serve the parts
// that htmx swaps in too.
(() => {
  // A click on a job row opens its history, as its summary would (the summary lies under the
  // row). Links and buttons keep their own click; selecting text opens nothing.
  document.addEventListener("click", (event) => {
    const row = event.target.closest(".job-row");
    if (!row || event.target.closest("a, button")) return;
    if (!getSelection().isCollapsed) return;
    const details = row.nextElementSibling;
    if (details instanceof HTMLDetailsElement) details.open = !details.open;
  });

  // hx-confirm asks in the dialog of the page, in the look of the UI, instead of window.confirm.
  // Its button says what the submit button of the form says, red for a destructive one (.danger);
  // Escape or Back drops the request.
  document.addEventListener("htmx:confirm", (event) => {
    const dialog = document.getElementById("confirm");
    if (!(dialog instanceof HTMLDialogElement)) return;
    event.preventDefault();
    const { ctx, issueRequest, dropRequest } = event.detail;
    dialog.querySelector("#confirm-text").textContent = ctx.confirm;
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
