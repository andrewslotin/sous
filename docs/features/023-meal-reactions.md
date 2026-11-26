# 23. Meal reactions

## Outcome

Each household member can mark a dated meal occurrence as liked or disliked while using Sous as that member. Reactions belong to that occurrence and member only. They are visible on the web day page and can be changed or cleared there; Sous does not infer a lasting food preference from them.

Depends on: [22. Household members](022-household-members.md).

## Scope

This feature adds browser controls, HTTP page reads and writes, and SQLite storage for meal reactions. It uses the household member records and stable member IDs introduced by feature 22. A meal occurrence is the stored meal row in its dated day; its date is derived from the containing ISO week and weekday.

The only stored reaction values are `like` and `dislike`. The absence of a row means the member has not reacted; it is not a third reaction value. Each member has at most one reaction for a meal. A reaction does not apply to another occurrence with the same name, another date, another member, or future copies of the meal. Reactions are not a recipe rating aggregate and do not become household profile preferences, even after repeated use.

This feature does not change MCP tools, MCP outputs or schemas, the shared week document, nutrition, meal content, or the household-member contract. It does not add an audit log, comments, counts, analytics, a profile-learning process, or a way to react to shopping lists or prep tasks.

## Behaviour

### Setting and clearing a reaction

- On a day page, each expanded meal shows the recorded reactions grouped as “Liked by” and “Disliked by”, followed by Like and Dislike controls for the member selected through feature 22. The groups list member display names in the feature 22 member order and are omitted when empty; there are no numeric counts or household consensus.
- The controls say which selected member they apply to. They use the selected UUID, not a display name supplied with the request. A browser can switch members through the feature 22 member selector, but it cannot edit another member's reaction while a different member is selected.
- With no member selected, the recorded reaction groups remain visible and the controls are replaced by “Choose who you are to react.” Activating that prompt opens and moves focus to the feature 22 member selector. Choosing or introducing a member makes that member's controls available without reloading the page.
- Choosing Like stores `like`; choosing Dislike stores `dislike`. Choosing the already selected choice clears that member's reaction for that meal. Choosing the other choice replaces it.
- A meal with no reaction remains unmarked. The page does not calculate a total, average, or household consensus.
- Reaction changes are saved immediately over HTTP. Show the stored selection after the response. While a write is pending, disable only that member's two controls for that meal. On failure, restore the last confirmed selection and show the existing household save-error notice wording, “Couldn't save. Try again.” Do not silently leave an optimistic selection displayed as saved.
- A page loaded before another browser changes a reaction can be stale. Each write is an unconditional set or clear for one pair; concurrent writes to that same pair are last-committed-write-wins. A successful write returns the resulting state. The next page load reads the latest committed state.
- When no household members exist, show no reaction controls, groups or reaction-specific empty-state message. This is a supported state until a member is added.

### Occurrence identity and replacement

- A reaction is keyed by the stable meal ID and member ID. The containing date is resolved from the meal's current day and week; date is not accepted from the browser and is not stored redundantly.
- Full-week replacement in `save_week` deletes the old day rows, which cascade through meals. Before that deletion, the write transaction must retain reactions whose meal IDs also occur in the validated replacement document. Restore those reactions after the replacement meals are inserted, preserving each member's value. Reactions for omitted meal IDs are deleted. A retained meal ID keeps its reactions even if its date or position changes within that replacement.
- A replacement that creates a new meal ID starts with no reactions, even if its name, recipe, and date match an old meal. A removed meal's reactions are removed. A week write failure or revision conflict changes neither meal content nor reactions.
- The member foreign key uses `ON DELETE CASCADE`, so any future or direct member deletion cannot leave orphaned reactions. Feature 22 exposes no member deletion operation. Reactions do not affect the week revision: saving reactions alone must not cause `save_week` to return `revision_conflict`.

## Interface and visual treatment

- Reactions appear inside each meal's expanded content, after the meal's existing recipe and nutrition content. They do not change the collapsed meal row, its nutrition, ordering, or expansion behavior.
- The “Liked by” and “Disliked by” labels use `label` type and the names use `small`; both use `ink-muted`, with names remaining readable text rather than coloured badges. The selected member's name and two square, text-labelled buttons, “Like” and “Dislike”, follow beneath them.
- Selected state uses the standard `ink` border and `surface-sunken` fill; unselected state uses the existing `line-strong` border and `surface` fill. Text uses `small` and `ink`. Hover and keyboard focus use the existing surface hover and standard focus outline. Do not use blue, red, or yellow for reactions: those colours and shapes retain their existing Sous, shopping, and prep meanings.
- Keep the reaction summary and controls in the meal column, wrap names and controls on narrow screens, and preserve a usable touch target of at least 40px. Use only existing design tokens. Add the reaction summary and control composition to the design system in the same change; it introduces no new token or primary treatment.
- Controls have accessible names that include both the selected member name and action (for example, “Like for Alex”). Expose selected state programmatically. They are keyboard operable in Like, Dislike order.

## Interface contract

### Storage

- Add a versioned SQLite migration for `meal_reactions`: `meal_id` references `meals(id) ON DELETE CASCADE`; `member_id` references the feature 22 household-member primary key `ON DELETE CASCADE`; `value` is non-null and checked to `like` or `dislike`; primary key is `(meal_id, member_id)`. Use `STRICT` storage and add an index on `member_id` for member-deletion cascades.
- The table has no date column, revision column, or history rows. The occurrence date is derived by joining meal → day → week.
- Do not add `meal_reactions` to `WEEK_ROWS` or otherwise include it in `week_revision`. Reactions are not fields in `WeekDocument`, `Meal`, or any MCP result. The browser page payload may carry a separate reaction map alongside the existing week document.
- The week replacement transaction preserves reactions by meal ID as described above. It must use the validated replacement meal IDs, not meal names or serialized display content. It must not preserve reactions for IDs belonging to another week.

### Browser page data and reads

- Extend the HTML `Page::Week` payload with the household members required for the summary and controls and the reactions for meals in that week. Keep reactions outside `WeekDocument`; do not change the JSON shape returned by `GET /api/<year>/<week>` or `GET /api/<date>`.
- Read the week, household members, and reactions in one read transaction so each HTML page has a coherent snapshot. A missing member list is empty. The week API and MCP continue to return their existing shapes with no reaction data.
- Reactions in the page payload have the shape `{ mealId, memberId, value }`, one row per stored pair, ordered by meal position/date and member display order or by stable IDs where ordering is not defined. Do not include reactions for meals outside the requested week.

### HTTP writes

- Add `PUT /api/meals/{mealId}/reactions/{memberId}` with JSON body `{ "value": "like" | "dislike" }`. It creates or replaces only that pair and returns HTTP 200 with `{ "mealId", "memberId", "value" }`.
- Add `DELETE /api/meals/{mealId}/reactions/{memberId}` to clear only that pair. It returns HTTP 204 when the pair existed or was already absent. Both operations are idempotent with respect to the requested final state.
- Validate canonical lowercase UUID path segments, and verify both referenced records exist. A syntactically valid meal in any stored week is eligible; the browser must not submit an occurrence date. Member IDs are resolved against feature 22's household-member table.
- Write one pair atomically on the existing write connection. `PUT` uses an upsert; `DELETE` removes only the matching pair. There is no revision token and no write to the week aggregate. Use the same allowed `Host` and `Origin` checks as `PUT /api/profile/{key}`; do not enable broad CORS.
- The endpoint does not authenticate the selected member: anyone who can reach it and knows a member ID can change that member's reaction. The browser uses the locally selected member ID as a convenience, matching feature 22's trust model.
- For both routes, apply request checks in this order: 403 `forbidden` for a disallowed `Host` or `Origin`; 400 `invalid_input` for a malformed UUID path; 404 `meal_not_found` for a missing meal; 404 `member_not_found` for a missing member; for PUT only, 415 `unsupported_media_type` unless the media type is `application/json`; for PUT only, 413 `payload_too_large` over 64 KiB; for PUT only, 400 `invalid_input` for malformed JSON, missing/wrongly typed `value`, unknown fields, or a value other than `like`/`dislike`; 503 `service_unavailable` for a database failure; otherwise the success response above.
- Mutation responses do not return recipe or profile text. All other methods on these routes return 405 with an accurate `Allow` header. With no write configuration, writes return 503.

## Documentation

- [Technical design](../technical-design.md): document `meal_reactions` and its foreign keys; document the browser-only reaction controls and routes as the feature 17-style HTTP write exception; state reactions are excluded from week revisions and MCP contracts; describe coherent reaction reads and replacement preservation.
- [OpenAPI document](../openapi.json): add the two reaction routes, schemas, status codes and error bodies. Keep existing week response schemas unchanged.
- [README](../../README.md): describe meal reactions as browser-editable, occurrence-specific feedback, with no automatic profile update.
- [Design system](../design-system.md): add the reaction summary, selected-member controls, unselected prompt, states, layout and exact use of existing tokens.
- [Feature tracker](../README.md): add feature 23, depending on feature 22.
- Do not edit the MCP guide, MCP tool list or MCP schemas for this feature.

## Acceptance criteria

1. A selected household member can set Like, change it to Dislike, and clear it for one meal; another member's state is independent. Reloading shows the committed state and the grouped member names.
2. Two occurrences with the same meal name have independent reactions. A reaction is never copied to another date, meal ID, member, or future week.
3. With no selected member, existing reactions remain visible and the page prompts the visitor to choose who they are before reacting. An empty member list renders without reaction controls, groups or a reaction-specific empty-state message.
4. Reaction writes are saved immediately, are scoped to one pair, return the resulting state, and safely restore the last confirmed UI state on failure. Same-pair concurrent writes follow last-committed-write-wins.
5. Full-week replacement preserves all reactions for meal IDs retained in the submitted week, including when a retained meal moves day or position; it removes reactions for omitted IDs and does not attach reactions to new IDs. A failed/conflicting replacement changes neither meals nor reactions.
6. A reaction write does not change the week revision or cause a stale-week conflict. `WeekDocument`, both week API responses and every MCP result retain their existing shape and contain no reactions.
7. A missing meal or member returns its documented 404; malformed request data returns its documented 400; database failures return 503. Disallowed Host or Origin returns 403.
8. The foreign keys prevent orphaned reactions: deleting a member or meal removes its reactions.
9. Reaction controls are accessible by keyboard and screen reader, have at least 40px targets, wrap at 320px, and follow the design system in light and dark themes. Existing meal layout and collapsed rows remain unchanged.

## Verification

- Rust tests with a temporary SQLite database cover set, replacement, clear, repeat clear, invalid values/IDs, missing meal/member, member cascade, meal cascade, and safe errors.
- A save-week integration test starts with reactions on retained and removed meals, performs a full-week replacement with a retained meal moved to another day, and verifies that only the retained meal's reactions survive. Cover an invalid replacement and a stale revision to prove reactions remain unchanged on rollback/conflict.
- Revision tests show that adding, changing and deleting a reaction leave the week revision unchanged, while all current week content remains covered by that revision.
- HTTP tests cover the documented status order, Host/Origin protection, media type and body limit, idempotent PUT/DELETE, and the absence of reaction fields from existing week and MCP responses.
- Browser tests cover per-member independent states, the grouped member names, choosing and switching the active member, the unselected prompt, selecting and clearing with pointer and keyboard, reload persistence, pending controls, failed-write rollback, empty membership, accessible names and selected state, narrow wrapping, and no change to the collapsed meal row.
- Capture day pages at 375px and 1280px in light and dark with a meal expanded and multiple members; verify existing tokens, contrast, focus, and layout.
