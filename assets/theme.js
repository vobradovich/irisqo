// The theme: the system's, or the opposite of it kept in this browser.
// Loaded in <head> without defer, so the page is drawn in its theme from the start.
// The switch flips what is shown: to the system's theme drops the override, so the page
// follows the system again; the other way stores it. Other tabs follow through `storage`.
(() => {
  const root = document.documentElement;
  const KEY = "irisqo-theme";
  const dark = matchMedia("(prefers-color-scheme: dark)");
  const system = () => (dark.matches ? "dark" : "light");
  const read = () => {
    try {
      const value = localStorage.getItem(KEY);
      return value === "light" || value === "dark" ? value : null;
    } catch {
      return null; // storage blocked: the system's
    }
  };
  let override = read();
  // `data-theme` (Pico) only with an override; `data-theme-shown` picks the switch's icon
  const apply = () => {
    if (override) root.dataset.theme = override;
    else delete root.dataset.theme;
    root.dataset.themeShown = override ?? system();
  };
  apply();

  document.addEventListener("DOMContentLoaded", () => {
    const button = document.getElementById("theme-toggle");
    if (!button) return;
    const label = () => {
      const text = root.dataset.themeShown === "dark" ? "Switch to light theme" : "Switch to dark theme";
      button.setAttribute("aria-label", text);
      button.title = text;
    };
    const update = () => { apply(); label(); };
    update();
    button.hidden = false;
    button.addEventListener("click", () => {
      const target = root.dataset.themeShown === "dark" ? "light" : "dark";
      override = target === system() ? null : target;
      try {
        if (override) localStorage.setItem(KEY, override);
        else localStorage.removeItem(KEY);
      } catch { /* not kept */ }
      update();
    });
    dark.addEventListener("change", update);
    addEventListener("storage", (event) => {
      if (event.key !== KEY && event.key !== null) return;
      override = read();
      update();
    });
  });
})();
