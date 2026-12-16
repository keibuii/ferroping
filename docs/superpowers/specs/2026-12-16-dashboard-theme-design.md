# Dashboard theme choice: design

**Intent.** Let a user pick the dashboard's light or dark colours. Until now they only
followed the system setting.

**Behaviour**
- A switch in the header, on every page and on the login page: dark or light. Dark is the
  default, whatever the system's setting. (A first version was a select with a third
  choice, Auto; it was dropped as more than needed.)
- The choice is kept in the browser (`localStorage`), per browser, and survives a logout.
- No flash of the other theme while a page loads.
- Without JavaScript the switch is hidden and the dashboard is dark.

**Approaches**
- *Browser storage and a small blocking script* (chosen): nothing to store or migrate.
- *The `settings` table*: ferroping has one admin password, so everybody would share one
  choice.
- *A cookie read by the server*: no script needed before the first paint, but every page's
  template would need the value.

**Fixed along with it**
- `app.css` and the scripts were cached for a day at a fixed URL, so after an upgrade the
  new switch could be unstyled for a day. Their URLs now carry a hash of the content.
- Forms moved 7.5 px sideways between pages with and without a scrollbar.
- Links were too dark to read easily on the dark background.

**Not included:** more themes, or syncing the choice between browsers.
