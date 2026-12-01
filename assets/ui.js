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

  // Polling (hx-trigger="every …") skips its turns while the tab is hidden: no queries for a page
  // nobody sees. The next turn after the tab shows again brings it up to date.
  document.addEventListener("htmx:before:request", (event) => {
    if (document.hidden && event.target.matches?.('[hx-trigger^="every"]')) event.preventDefault();
  });
})();
