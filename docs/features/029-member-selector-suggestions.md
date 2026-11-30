# 29. Member selector with name suggestions

## Outcome

The footer no longer lists every household member. It shows one link: "Introduce yourself" when no one is chosen, or "Hi, Ana!" and "Not you?" when Ana is. Either link opens the "Your name" form. As you type, the field suggests the household's matching names above it, and choosing one picks that member. Typing an existing name in another case and choosing Add picks that member too, instead of reporting that the name is taken.

Depends on: [25. Quiet member selector](025-quiet-member-selector.md), [27. Rate meals from the row](027-rate-meals-from-the-row.md).

## Scope

This feature changes only the browser's member selector: what it shows, how a member is chosen, and where focus goes. It brings the app in line with the design system's MemberSelector (design system version `1795963979-7d12`).

It does not change `/api/members`, the `household_members` table, the uniqueness of names under Unicode case folding, the `sous-member` local-storage key, the reconciliation of a saved ID, the reaction routes or MCP. The `409 member_name_taken` response stays as it is; only what the page does with it changes. Feature 22's trust model is unchanged: the choice is a local convenience, not a login.

Out of scope: fuzzy or accent-insensitive matching ("jose" finding "José"), and renaming or removing members from the footer.

## Behaviour

"Ana" below stands for the member's display name. "Household order" is the order `GET /api/members` returns.

### States

| State | The selector shows |
| --- | --- |
| List not loaded yet | Only its live region |
| No one chosen | The link "Introduce yourself" |
| Ana chosen | "Hi, Ana!", then the link "Not you?" |
| Form open | The `label` "Your name", the field, and the links "Add" and "Cancel" |

- "Introduce yourself" and "Not you?" both open the form with an empty field.
- After "Not you?", Ana stays chosen until someone else is chosen or added. Cancel brings back "Hi, Ana! Not you?".
- The "You are" group, the name buttons and the middle dot are removed. "Not Ana?" becomes "Not you?".

### Suggestions

- The list opens when the trimmed draft is not empty and is part of at least one member's display name, ignoring case: "an" matches Ana, Joanna and DANIEL. Compare with `toLowerCase()` on both sides.
- Names that start with the draft come first, then names that contain it elsewhere. Each group keeps household order. At most 6 show.
- Each row shows the name with the matched part in a `<mark>`. If lower-casing changes a name's length (for example "İ"), the row shows that name without a `<mark>`.
- With no match there is no list, and Add adds the draft as a new member.
- The chosen member is suggested like anyone else.

### Keys and pointer

| Input | Result |
| --- | --- |
| Typing | Opens the list if anything matches, and clears the active row |
| Click or tap on a row | Chooses that member |
| ArrowUp | Moves the active row away from the field, toward weaker matches. From no active row it lands on the best match. It wraps from the farthest row to the best match. |
| ArrowDown | Moves the active row toward the field. From the best match, or from no active row, it wraps to the farthest row. |
| Enter with a row active | Chooses that member |
| Enter with no row active, or Add | Adds the draft (see below) |
| Escape | Closes the list if it's open; otherwise cancels the form |
| Focus leaving the field | Closes the list |

- A row's `mousedown` calls `preventDefault()`, so the field keeps focus and a tap or click still lands on the row.
- Arrow keys do nothing while the list is closed.

### Adding

- Add sends `POST /api/members` with the draft, as now. A 201 adds and chooses the new member.
- A 409 `member_name_taken` chooses the member in its body: the same result as choosing them from the list, with no message. Because the server compares names under Unicode case folding, "ana" chooses Ana even when the page's list is out of date.
- Any other failure shows "Couldn't add your name. Try again." and keeps the form and the draft, as now.

### Choosing

- Choosing a member, from the list or through Add, stores their ID under `sous-member`, closes the form, clears the draft and announces "Hi, Ana!" once in the live region, which stays visually hidden.
- Cancel, or Escape with the list closed, closes the form and clears the draft and any message.

### Focus

- When the form opens, focus moves to the field.
- After a choice or a successful Add, focus moves to "Not you?".
- When Cancel or Escape closes the form, focus moves to "Not you?", or to "Introduce yourself" if no one is chosen.
- While you move through the suggestions, focus stays in the field.

### In flight

- While a request is in flight, every link is disabled, the list is closed and stays closed, and Cancel and Escape do nothing.

### Reaction icons with no one chosen

Feature 27's behaviour stays: choosing a reaction icon with no one chosen scrolls to the selector, says "Choose who you are to rate meals.", and keeps the icon for whoever is chosen next. Only the focus target changes, because there are no name buttons:

- to the field: the icon opens the form if it is closed, with an empty field, as "Introduce yourself" does;
- to "Try again" after a load error.

The rules for waiting while the list loads or a request is in flight, and for dropping the move when focus has gone elsewhere, are unchanged.

### Load error

- "Couldn't load household members." with the link "Try again", which retries the load, as now.

## Interface and visual treatment

Use only existing tokens. The selector carries no primary colour, no shape, and no Buttons.

- **Section:** keep the `<section aria-label="Household member">`, centred, between the Footer link and the theme row, and the footer's first child on the household page.
- **Text:** everything is `small` (14px/20px) and wraps anywhere, so an 80-character name wraps inside the column at 320px.
- **Greeting:** "Hi, " and "!" in `ink-muted`, the name in `ink`, then "Not you?". The line is centred and wraps.
- **Links:** "Introduce yourself", "Not you?", "Add", "Cancel" and "Try again" keep feature 25's link style.
- **Form:** feature 25's row: the `label` "Your name", the field, "Add" and "Cancel", centred and wrapping, `space-4` apart. The field keeps its style: at most 12em wide and never wider than the column, with only a 1px `line-strong` rule under it.
- **List:**
  - It opens above the field, left-aligned with it, `space-1` above it, and lies over the content above the footer. This keeps it clear of an on-screen keyboard.
  - It is `surface` with a 1px `line` border and square corners, at most the column's width, so it never gets wider than the screen.
  - It uses `flex-direction: column-reverse`, so the best match, first in the DOM, is the row nearest the field.
  - Each row is at least 44px tall, `small` `ink-muted`, wrapping anywhere. The `<mark>` is `ink` at weight 600 with no background. A hovered or active row is `surface-sunken` with `ink` text.
  - No footer ancestor may clip it: nothing between the list and the page may have `overflow: hidden`, and it stacks above the page content.
- **Semantics:**
  - The field has `role="combobox"`, `aria-autocomplete="list"`, `aria-expanded`, `aria-controls` pointing to the list, and `aria-activedescendant` naming the active row (absent when no row is active).
  - The list has `role="listbox"` and `aria-label="Household members"`. Each row has `role="option"`, an ID, and `aria-selected` (true only for the active row).
- **Messages:** one polite `role="status"` region, always mounted, `space-3` below the rest when it has text, taking no space when empty. It holds "Hi, Ana!" (visually hidden), "Couldn't add your name. Try again.", "Couldn't load household members." with "Try again", or "Choose who you are to rate meals.".
- **Disabled:** disabled links are `ink-faint` with no hover.

## Documentation

- [Design system](../design-system.md):
  - Rewrite the Member selector entry to match this spec and the design system's MemberSelector: the four states, the suggestions, the keys, the list's look, the semantics, the messages, adding an existing name, and the focus moves.
  - Brand words: remove "You are", "Not Ana?", "That name is already in use." and "Choose Ana" from the member selector's words, and add "Not you?". "Hi, Ana!" stays the app's one exclamation mark.
  - `label` uses: remove `YOU ARE`.
  - Meal reactions, No chosen member: change the focus target to the field, opening the form if it is closed, or "Try again" after a load error.
- [README](../../README.md): in the members paragraph, say that you pick yourself by typing your name, which suggests the household's names.
- [Feature tracker](../README.md): add feature 29, depending on features 25 and 27.
- No change to the technical design, OpenAPI document or MCP guide: the 409 response is unchanged.

## Acceptance criteria

1. **No one chosen:** the selector shows only "Introduce yourself". No name, "You are" or middle dot appears in any footer.
2. **Chosen:** with Ana chosen it shows "Hi, Ana! Not you?". "Not you?" opens the form with focus in the empty field and Ana still chosen. Cancel brings back the greeting with focus on "Not you?".
3. **Matching:** with Ana, Ben and Joanna, typing "a" lists Ana nearest the field and Joanna above her, each with the "A" or "a" in a `<mark>`. Typing "BEN" lists Ben with "Ben" marked. Typing "x" shows no list.
4. **Order and limit:** names starting with the draft come before names containing it, each in household order, and no more than 6 rows show.
5. **Pointer:** a click or tap on a row chooses that member, moves focus to "Not you?", and announces "Hi, Ana!" once.
6. **Keys:** ArrowUp, ArrowDown, Enter and Escape behave as in the table, including wrapping at both ends. Focus stays in the field throughout, and `aria-activedescendant` follows the active row.
7. **Existing name:** adding "ana" when Ana exists chooses Ana, shows no "already in use" message and creates no new member. A list that hasn't seen Ana yet gives the same result.
8. **New name:** adding a name that matches no one adds and chooses that member, as now. A failed add shows "Couldn't add your name. Try again." and keeps the draft.
9. **Reaction icons:** with no one chosen, a reaction icon opens the form if it is closed and focuses the field, or "Try again" after a load error, and shows "Choose who you are to rate meals.".
10. **In flight:** every link is disabled and `ink-faint`, no list shows while typing, and Cancel and Escape do nothing.
11. **Semantics:** the field is a combobox with `aria-expanded` and `aria-controls`; the list is a listbox named "Household members" whose rows are options with `aria-selected`.
12. **Layout:** the list opens above the field, isn't clipped by the footer, has rows at least 44px tall, and is never wider than the column. At 320px an 80-character name wraps in the greeting and in the list with no horizontal overflow.
13. **Themed:** every state follows the design system in light and dark.

## Verification

- Update the feature 22 and 25 browser tests (`member_*` and `quiet_member_*`) to the new states, words and focus targets. Keep every behaviour they cover: persistence, reconciliation, storage unavailable, add and load failures with retry, busy state, no navigation, the single announcement, and the member not being sent with other requests.
- Replace the tests that the new design removes: `member_duplicate_name_offers_the_existing_member` (with a test for criterion 7, including a 409 for a name the page's list didn't have), `quiet_member_unselected_layout`, `quiet_member_not_you_presses_the_current_name` and `quiet_member_names_are_buttons_not_radios`.
- Update the reaction prompt tests (`reaction_prompt_*`) to the new focus target.
- Add browser tests for:
  - matching, ordering, the 6-row limit and the `<mark>`;
  - a name whose length changes when lower-cased, shown without a `<mark>`;
  - pointer choice, with the field keeping focus until the row is chosen;
  - each arrow key, Enter and Escape, including wrapping;
  - focus leaving the field closing the list;
  - the combobox and listbox attributes;
  - the list's position above the field and its 44px rows.
- Screenshot the day page and the household page at 375px and 1280px, in light and dark, in these states: no one chosen, Ana chosen, the form with three suggestions, the form with no match, and the load error. Also screenshot 320px with an 80-character name in the greeting and in the list. Check them against the design system before asking the user for a visual check.
