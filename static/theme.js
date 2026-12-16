// The theme choice (Auto, Light, Dark). base.html loads this file without `defer`, so it
// runs before the page is first painted: a saved theme never flashes the other one. It is
// a file because the CSP (`script-src 'self'`) forbids inline scripts.
//
// `data-theme` on <html> overrides the system's light/dark setting (see app.css). Auto is
// the absence of the attribute and of the saved value.
(() => {
  const KEY = "ferroping-theme";
  const root = document.documentElement;
  const apply = (theme) => {
    if (theme === "light" || theme === "dark") root.dataset.theme = theme;
    else delete root.dataset.theme;
  };

  // Storage can be blocked by the browser's privacy settings: then the choice still
  // works, but only until the next page.
  try {
    apply(localStorage.getItem(KEY));
  } catch {}

  document.addEventListener("DOMContentLoaded", () => {
    const select = document.getElementById("theme");
    select.value = root.dataset.theme || "auto";
    select.hidden = false; // hidden in the HTML: without JavaScript it would do nothing
    select.addEventListener("change", () => {
      apply(select.value);
      try {
        if (select.value === "auto") localStorage.removeItem(KEY);
        else localStorage.setItem(KEY, select.value);
      } catch {}
    });
  });
})();
