// The dark/light switch. Dark is the default. base.html loads this file without `defer`,
// so it runs before the page is first painted: a saved light theme never flashes dark. It
// is a file because the CSP (`script-src 'self'`) forbids inline scripts.
//
// `data-theme="light"` on <html> selects the light colours (see app.css); without the
// attribute the page is dark.
(() => {
  const KEY = "ferroping-theme";
  const root = document.documentElement;
  const apply = (light) => {
    if (light) root.dataset.theme = "light";
    else delete root.dataset.theme;
  };

  // Storage can be blocked by the browser's privacy settings: then the switch still
  // works, but only until the next page.
  try {
    apply(localStorage.getItem(KEY) === "light");
  } catch {}

  document.addEventListener("DOMContentLoaded", () => {
    const dark = document.getElementById("theme");
    dark.checked = root.dataset.theme !== "light";
    dark.closest("label").hidden = false; // hidden in the HTML: it needs JavaScript
    dark.addEventListener("change", () => {
      apply(!dark.checked);
      try {
        localStorage.setItem(KEY, dark.checked ? "dark" : "light");
      } catch {}
    });
  });
})();
