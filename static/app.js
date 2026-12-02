// Dashboard behaviour that used to be inline `onclick`/`onsubmit` attributes. The CSP
// (`script-src 'self'`) forbids inline handlers, so it lives in this file.

// A form with `data-confirm="question"` asks before it is submitted.
document.addEventListener("submit", (e) => {
  const message = e.target.dataset && e.target.dataset.confirm;
  if (message && !confirm(message)) e.preventDefault();
});

// A button with `data-copy-from="element-id"` copies that element's text.
document.addEventListener("click", (e) => {
  const button = e.target.closest("[data-copy-from]");
  if (!button) return;
  const source = document.getElementById(button.dataset.copyFrom);
  if (source) navigator.clipboard.writeText(source.textContent);
});
