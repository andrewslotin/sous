# 22. Household members

## Outcome

People in one household can identify themselves to Sous by choosing an existing household member or introducing themselves with a display name. Each member has a stable UUID. The browser remembers the chosen member on that device, without accounts, authentication or a server-side user session.

Depends on: [19. Back link on the household page](019-household-back-link.md).

## Scope

- Store household member identities in SQLite, independently of weekly plans and profile text.
- Expose a read endpoint for the household's members and a write endpoint to introduce a member.
- Let a browser choose an existing member or add a new one, and persist that selection locally.
- Make the current selection visible and changeable from the meal-planning interface.

Out of scope:

- Authentication, accounts, passwords, authorization, invitations, household switching, or syncing a selection across browsers.
- Renaming or deleting members, merging duplicate identities, or transferring data between members.
- Meal reactions, attribution of existing data, changes to MCP tools or MCP context, and any other MCP behavior.
- Adding member IDs to meal-plan, profile or shopping data.

## Behaviour

### Member identity

- A member is one person in the single household served by this Sous database. It has a server-generated UUID v4 `id` and a `displayName`.
- UUIDs are stable for the lifetime of the member and are returned in canonical lowercase, hyphenated form.
- A display name is trimmed of leading and trailing Unicode whitespace before validation and storage. It must contain 1–80 Unicode scalar values after trimming. CRLF and other line breaks are invalid; other internal whitespace is preserved. Names are plain text, never HTML or Markdown.
- Display names are unique under Unicode caseless comparison after trimming. The stored display name keeps the user's spelling and capitalization. A name that differs only by case or Unicode case-folding equivalent is a duplicate. There is no rename or delete operation in this feature, so an introduced name remains reserved.
- An empty member collection is a normal state. Meal planning and every existing page continue to work without a selected member.

### Choosing and introducing a member

- The member control is available in the shared footer on every page kind, above the theme toggle and alongside the existing Household footer link wherever that link appears. It is also available on the household profile page above its theme toggle; the profile page keeps its existing back link and still has no Household footer link.
- With no local selection, the control says "Choose who you are" and offers the existing members plus an "Introduce yourself" action. The page remains usable without choosing.
- Choosing an existing member immediately saves its UUID in browser local storage and shows that member's display name in the control.
- "Introduce yourself" opens an inline form with a required display-name field and an "Add and choose" button. A successful creation selects the returned UUID and saves it locally. A duplicate name leaves the form open, identifies the existing member by name, and offers that member as a direct selection. Other failures leave the name in the field and show a retry message. A "Cancel" button, or Esc in the name field, closes the form without adding anyone, clears the field and any message, and returns focus to "Introduce yourself".
- A selected member's control greets the member by display name and offers a "Not <display name>?" button. That button returns to the existing-member choices and "Introduce yourself" action. Choosing or adding a member updates the selection without reloading or changing the current route.
- The browser stores only the selected UUID under the local-storage key `sous-member`. It does not store the member list or display name as a second source of truth. On load, the browser fetches the member list. If the saved UUID is absent from the list, remove it and show the unselected state. If storage is unavailable, the control works for the current page session but does not persist across reloads.
- The selected member is a local convenience only. It is not proof of identity, is not sent with existing page or API requests, and does not change what an unauthenticated visitor can read or write.

## Interface contract

### Storage

- The next versioned migration adds a STRICT `household_members` table with `id` TEXT primary key, `display_name` TEXT not null, and `name_key` TEXT not null unique. The ID is a lowercase canonical UUID v4. `name_key` is computed by trimming Unicode whitespace and applying Unicode case folding; it is used only for uniqueness and is not returned by the API.
- The application validates display names before insert and stores the trimmed display name. The database unique constraint is the final guard against concurrent duplicate introductions. Existing profile rows and weekly-plan tables are untouched.
- The member list is ordered by `name_key`, then `id`, for stable output. Since names are unique by `name_key`, the ID is a deterministic tie-breaker only.

### HTTP API

- `GET /api/members` returns `{ "members": [ { "id": "<uuid>", "displayName": "<name>" } ] }`, including an empty array when no member has been introduced. It returns 503 `service_unavailable` on a database failure.
- `POST /api/members` accepts exactly `{ "displayName": string }` and creates one member. On success it returns 201 with `{ "id": "<uuid>", "displayName": "<trimmed name>" }`.
- POST checks run in this order: 403 `forbidden` for a disallowed `Host` or `Origin`; 415 `unsupported_media_type` unless the media type is `application/json` (case-insensitive, parameters allowed); 413 `payload_too_large` above 64 KiB; 400 `invalid_input` for malformed JSON, extra or missing fields, a wrong value type, a blank or overlong name, or a name containing a line break; 409 `member_name_taken` when the caseless name is already in use; 503 `service_unavailable` for a database failure; otherwise 201.
- Duplicate detection and insertion are atomic. If two simultaneous requests introduce caseless-equivalent names, exactly one returns 201 and the other returns 409 `member_name_taken` with `{ "error": { "code": "member_name_taken", "message": "That name is already in use." }, "member": { "id", "displayName" } }`. The `member` is the existing matching member, allowing the browser to offer it for selection. No second row is inserted.
- GET also answers HEAD. Methods other than GET, HEAD and POST on `/api/members` return 405 with `Allow: GET,HEAD,POST`. Responses carry `Cache-Control: no-store`.
- POST reuses the `/mcp` host and origin protections used by `PUT /api/profile/{key}`. `Host` must be in `SOUS_MCP_ALLOWED_HOSTS`; an `Origin`, if present, must be the request's own origin or be listed in `SOUS_MCP_ALLOWED_ORIGINS`. Sous does not answer cross-site CORS preflight.
- Error bodies use the existing `{ "error": { "code", "message" } }` shape. Add `member_name_taken` to the error code enum and document the optional `member` object on this 409 response. All schemas reject additional properties.
- Add both methods and their response schemas to the OpenAPI document. `/api/members` is matched before the existing API year/date and week routes.

### Web page

- Use the shared footer location and wording defined above on all page kinds where the footer is present. The household page's picker comes after its profile content and before the theme toggle.
- The unselected state lists existing members by display name as buttons. The list is usable by keyboard and each button's accessible name is the member's display name. An empty list shows no text in place of the choices; the control still offers "Introduce yourself".
- The introduction field has the label "Your name" and uses the existing Text field and Button components. The primary action reads "Add and choose", followed by a "Cancel" button. The duplicate message reads "That name is already in use." and includes a button named "Choose <display name>". A non-duplicate failure reads "Couldn't add your name. Try again.".
- While a request is in flight, disable the picker actions and the submit button. Keep the entered name after validation, conflict or service failure. On success, close the introduction form and show the newly selected display name.
- Announce selection, errors and successful introduction in one polite `role="status"` live region owned by the control. Keep the region mounted while its text is empty.
- If loading the member list fails, keep the rest of the page usable and show "Couldn't load household members. Try again." with a retry button. Do not discard a stored selection solely because the list request failed; reconcile it only after a successful response.
- The control never claims that the selected member is authenticated. Its visible label is "Hi, <display name>" with a "Not <display name>?" button when selected, and "Choose who you are" when unselected. A selection or successful introduction is announced as "Hi, <display name>".

### Design system

[`design-system.md`](../design-system.md) gains a **Member selector** component entry in the same change:

- It uses existing `surface`, `line`, `line-strong`, `ink`, `ink-muted`, and focus tokens only; no raw colors or new primary treatment.
- The selected identity, member choices, inline introduction form, empty state and error/status messages follow the existing type scale, button, text-field, spacing and live-region patterns. Long display names wrap within the 560px column and do not cause horizontal overflow at 320px.
- Its words are the exact labels and status text specified above. No emoji are used.
- Document the footer placement, including the household page placement, and retain the blue-circle/red-square/yellow-triangle meanings for the existing primaries.

### Documentation

- [Technical design](../technical-design.md): document `household_members`, the member list and create routes, method and status behavior, and the host/origin protection exception for `POST /api/members`. Clarify that a browser's selected UUID is local convenience data, not authentication.
- [OpenAPI document](../openapi.json): add the member collection and creation paths, member and conflict schemas, response codes and request limits.
- [README](../../README.md): describe member selection as a browser-local identity convenience, not an account system.
- [Design system](../design-system.md): add the Member selector and its words, state, layout and token use.
- No MCP guide, MCP tools, MCP context, or meal-reaction contract changes.

## Acceptance criteria

1. A fresh database returns an empty member list, and all existing meal-planning and profile pages remain usable with no member selected.
2. A browser can choose an existing member, immediately show the selected display name, and retain the UUID after reload on that browser. A different browser has no selection until its user chooses one.
3. A user can introduce a valid name; the server returns a stable UUID, stores the trimmed display name, and the browser selects that member without a route change. The UUID remains the same after restart and subsequent list requests.
4. Blank, overlong, wrong-type, extra-field and line-break names fail with `invalid_input`. Caseless-equivalent names are unique; competing duplicate requests create one row, and the loser can select the existing member from the 409 response.
5. If the locally saved UUID is absent from a successfully loaded member list, it is removed and the control returns to the unselected state. If loading fails, the page remains usable and the stored value is retained until a successful list response.
6. The member API enforces the documented host/origin, content-type, size, method and status contracts, including `Cache-Control: no-store` and `HEAD` behavior.
7. Selection is local only: no member value is added to existing requests or persisted profile/plan/shopping data, and it does not grant access or alter existing API permissions.
8. The selector follows the design system in light and dark themes, is keyboard accessible, announces its status, and has no horizontal overflow at 320px, including with a long name.
9. No meal reactions or MCP behavior, tool schema, server instruction or context response changes are introduced.

## Verification

- Backend and API tests: empty and populated member lists; UUID format and stable storage; trimming and name validation; Unicode caseless uniqueness including case-folding equivalents; duplicate 409 body; concurrent duplicate creation; request-check ordering; allowed and rejected Host/Origin; media type parameters; body limit; malformed and extra-field JSON; method and HEAD behavior; cache headers; and database failures.
- Browser tests: unselected empty and populated states, choosing an existing member, introducing a member, duplicate-name selection, retained selection after reload, invalid saved UUID reconciliation, list-load failure retaining local selection, retry, accessible labels and live announcements, and no navigation on selection.
- Browser screenshots at 375px and 1280px in light and dark themes, for the unselected state, introduction form and selected state. Include a long display name and check the 320px layout for overflow.
- Existing Rust and browser suites pass after implementation.
