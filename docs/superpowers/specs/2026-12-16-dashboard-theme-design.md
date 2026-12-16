# Dashboard theme choice: design

**Intent.** Let a user pick the dashboard's light or dark colours. Until now they only
followed the system setting.

**Behaviour**
- A select in the header, on every page and on the login page: Auto (follows the system,
  the default), Light, Dark.
- The choice is kept in the browser (`localStorage`), per browser, and survives a logout.
- No flash of the other theme while a page loads.
- Without JavaScript the select is hidden and the system setting applies, as before.

**Approaches**
- *Browser storage and a small blocking script* (chosen): nothing to store or migrate.
- *The `settings` table*: ferroping has one admin password, so everybody would share one
  choice.
- *A cookie read by the server*: no script needed before the first paint, but every page's
  template would need the value.

**Fixed along with it**
- `app.css` and the scripts were cached for a day at a fixed URL, so after an upgrade the
  new select could be unstyled for a day. Their URLs now carry a hash of the content.
- Forms moved 7.5 px sideways between pages with and without a scrollbar.
- Links were too dark to read easily on the dark background.

**Not included:** more themes, or syncing the choice between browsers.
