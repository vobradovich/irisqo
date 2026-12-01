// Copy buttons: <button data-copy="value">, or <button data-copy-next> for the text of the
// element after the button's parent (a heading and the block under it). A click copies the
// value, swaps the icon for a check (or a cross) and says so in a status region shared by
// the page. One listener on the document, so it serves the parts that htmx swaps in too.
(() => {
  // Over plain http (a network address) there is no clipboard API: the old way
  const legacyCopy = (text) => {
    const previous = document.activeElement;
    const field = document.createElement("textarea");
    field.value = text;
    field.setAttribute("readonly", "");
    field.className = "copy-field";
    document.body.append(field);
    field.select();
    try {
      return document.execCommand("copy");
    } catch {
      return false;
    } finally {
      field.remove();
      // the selection took the focus: give it back, or the keyboard lands at the top
      previous?.focus({ preventScroll: true });
    }
  };

  const copy = async (text) => {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      return legacyCopy(text);
    }
  };

  // One live region for every button: outside the buttons, whose content is not announced
  let region = null;
  let last = "";
  const say = (message) => {
    if (!region?.isConnected) {
      region = document.createElement("p");
      region.className = "sr-only";
      region.setAttribute("role", "status");
      document.body.append(region);
    }
    // VoiceOver skips a message equal to the last one: a no-break space makes it differ
    if (message === last) message += " ";
    last = message;
    region.textContent = "";
    requestAnimationFrame(() => { region.textContent = message; });
  };

  const timers = new WeakMap();
  const report = (button, ok) => {
    clearTimeout(timers.get(button));
    button.classList.remove("done", "failed");
    button.classList.add(ok ? "done" : "failed");
    say(ok ? "Copied" : "Copy failed");
    timers.set(button, setTimeout(() => {
      button.classList.remove("done", "failed");
      region.textContent = "";
    }, 1400));
  };

  document.addEventListener("click", async (event) => {
    const button = event.target.closest("button[data-copy], button[data-copy-next]");
    if (!button) return;
    // inside a link: only the copy
    event.preventDefault();
    event.stopPropagation();
    const text = button.hasAttribute("data-copy-next")
      ? (button.parentElement.nextElementSibling?.textContent ?? "")
      : button.dataset.copy;
    report(button, await copy(text));
  });
})();
