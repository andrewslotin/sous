# 27. Rate meals from the row

## Outcome

A member rates a meal from its row with a heart or a thumbs down, open or closed, without opening the meal. The row shows only the chosen member's own reaction, as a filled icon. Whoever cooks sees who liked and who disliked the meal in one sentence at the end of the open meal. The row also reads as clickable: `+`/`−` leads its label line, and with a mouse the name underlines.

Depends on: [23. Meal reactions](023-meal-reactions.md), [25. Quiet member selector](025-quiet-member-selector.md).

## Scope

This feature changes only how the browser shows and takes meal reactions, and how the meal row is laid out. It brings the app in line with the design system's MealCard, MealReactions and MealReactionSummary.

It does not change the reaction routes (`PUT` and `DELETE` `/api/meals/{mealId}/reactions/{memberId}`), their validation, the `meal_reactions` table, the page payload's `reactions`, MCP, or the member selector. Feature 23's write rules stay: the pressed state is the last confirmed value, writes for one member and meal are serialised, a failure keeps the confirmed state, and focus returns to the control after it re-enables. The shopping and prep cards keep their `+`/`−` where it is. Feature 23's rule "Do not change the collapsed meal row" no longer holds.

## Behaviour

"Ana" below stands for the chosen member's display name.

### Row

- The row keeps its parts: the meal type, the badges, the name and the kcal. It adds `+`/`−` at the start of the label line and, when the household has members, the two reaction icons at the end of the name line.
- A click or tap anywhere on the row opens or closes the meal, except on the icons and the apron around them. Enter and Space on the toggle do the same.
- The icons show in the closed and the open row alike. Choosing one never opens or closes the meal.
- The gap between the icons, and `space-2` to the left of the heart, take taps and do nothing, so a near miss neither rates nor opens the meal.

### Reactions with a chosen member

- The heart is "Like for Ana" and the thumbs down "Dislike for Ana", both with `aria-pressed`, in a group named "Reaction for Ana". Her name is not shown.
- Her current reaction is the filled icon. Choosing the filled icon clears the reaction (`DELETE`); choosing the other one sets or replaces it (`PUT`).
- The filled icon changes when the server confirms, never on the click.
- **Pending:** while a write for Ana and this meal is in flight, both icons for this meal are disabled. Other meals stay usable.
- **Failure:** the row shows "Couldn't save. Try again." in one live region, under the name, and the icons keep the confirmed state. The next write clears the message.

### Reactions with no chosen member

- Both icons show as outlines named "Like" and "Dislike", with no `aria-pressed`, in a group named "Reaction". They are never filled, even if a saved reaction exists for someone.
- Choosing either one sends the user to the member selector, and shows that it did:
  - The page scrolls smoothly until the selector is in view. With `prefers-reduced-motion: reduce` it jumps instead.
  - Focus moves to the selector's first name, or to "Introduce yourself", or to "Try again", whichever exists first.
  - That control shows the standard focus outline even when the icon was clicked with a pointer. It keeps the outline until focus leaves it.
  - The selector's live region says "Choose who you are to rate meals." in place of any message it held. The one exception is "Couldn't load household members.", which stays, since "Try again" is then the focus target.
  - The message stays until the selector's next message or action replaces or clears it: a choice says "Hi, Ana!", and "Introduce yourself" clears it.
- While the selector is still loading, or its target is disabled because adding a name is in flight, the page still scrolls to it, and the focus move and the message wait until the target is there and enabled. If focus moved elsewhere in the meantime, or a member got chosen (the add succeeded), both are dropped.
- The choice is kept. Once a member is chosen on this page, by their name, "Choose Ana" or an introduction, each kept choice is saved for them, and the meal's icon fills when the server confirms it.
  - One kept choice per meal: the latest icon chosen for it.
  - A kept choice sets that value; it never clears one. If the member already has that value saved for the meal, nothing is sent. A different saved value is replaced.
  - A failed save shows "Couldn't save. Try again." on that meal's row, as any failed write does.
  - Kept choices live only on the page: a reload or leaving the page forgets them.
- "Choose who you are to react." is removed. The selector's message replaces it.

### No members

- With no household members, nothing renders: no icons, no apron, no live region and no summary.

### Summary in the open meal

- The open meal ends with one sentence: "Liked by Ana and Ben. Disliked by Chiara."
- Names follow the member selector's order, joined with ", " and a final " and ": "Ana", "Ana and Ben", "Ana, Ben and Chiara".
- A side with nobody is left out ("Liked by Ana."). With no reactions at all, there is no sentence.
- Everyone is included, the chosen member too. It shows the last confirmed reactions, so it changes with the filled icon.
- It replaces the "Liked by" and "Disliked by" groups and the controls that the open meal shows now.

## Interface and visual treatment

Use only existing tokens. The icons and the summary carry no primary colour and no shape.

- **Structure:** a button can't hold buttons, so the row's toggle can no longer wrap the whole row. The row becomes a positioned grid (`div.meal-head`) holding, in DOM order:
  1. the label line: `+`/`−`, the type and the badges;
  2. the kcal;
  3. the toggle: a `<button>` holding only the name, with `aria-expanded` and `aria-controls`. Its `aria-describedby` points to the label line and the kcal, so a screen reader still hears the type, badges and kcal. Its `::after` is absolutely positioned over the whole row, so the whole row is its hit area;
  4. the reactions: the icon group, then the live region.
- **Grid:** two columns, `minmax(0, 1fr) auto`, `space-3` apart, `space-4` padding above and below.
  - Row 1: the label line on the left, the kcal right-aligned on the right, both centred on the line.
  - Row 2: the name on the left, `space-1` under the label line. The icons sit right-aligned on the right, under the kcal.
  - Row 3, full width: the live region.
- **Closed and open:** a closed row keeps the label line and the name on one line each. A name that doesn't fit ends in an ellipsis, and so does a badge that doesn't fit; `+`/`−` and the type are never cut. The full name stays the toggle's accessible name. An open row wraps both in full. So every closed row is the same height, whatever the name's length and whether or not the icons show, unless it shows a failure message.
- **`+`/`−`:** it leads the label line, `space-2` before the type, in `mono` 16px with a 14px line height, `ink-muted`, `aria-hidden`. It replaces the indicator at the end of the row, so nothing on the row's right but kcal and the icons.
- **Hover:** only under `@media (hover: hover)`, pointing anywhere on the row's hit area underlines the name in `line-strong` (1px, 4px offset) and turns `+`/`−` `ink`. Touch devices get no hover state; the `+` is the cue.
- **Focus:** the toggle's own outline is off; its `::after` takes the standard `focus` outline, so the ring outlines the whole row.
- **Icons:** a heart and a thumbs down, 20px SVG line drawings with a 1.5px `currentColor` stroke and round joins, `aria-hidden`. They are the only icons in the interface, and never emoji. Use the design system's paths.
  - Each is a 44px-square button with no border and no fill, `space-2` apart.
  - The icon is `ink-muted`, and `ink` on hover. Pressed, it is `ink` and filled. Disabled, it is `ink-faint` with no hover; a filled one stays `ink`.
  - The icon group sits above the toggle's `::after` (`position: relative`, `z-index: 1`) and carries a `space-2` padding on its left: that padding is the apron.
  - The drawings centre on the name line, and the thumbs down's drawing ends flush with the kcal above it. The 44px boxes overhang the 23px name line into the row's padding, so **the row is the same height with or without members**. The design system's values do this: `margin: calc(var(--space-1) - 10px) -12px -11px calc(-1 * var(--space-2))`.
- **Failure message:** `small` `ink-muted`, `space-2` under the name, wrapping anywhere. The live region takes no space while empty.
- **Summary:** a `<p>` in `small` `ink-muted`, wrapping anywhere, the open body's last child, `space-4` below the tip or whatever comes last. Plain text: no icons, no links, no `label` words.
- **Narrow:** at 320px an 80-character meal name ends in an ellipsis while the row is closed and wraps inside the left column while it is open. The icons stay on the right of the first name line, and nothing overflows horizontally.
- **Remove:** the `.reaction-groups`, `.reaction-controls`, `.reaction-member`, `.reaction-button` and `.reaction-prompt` styles, and the `.meal-main` and end-of-row `.meal-indicator` markup.

## Documentation

- [Design system](../design-system.md):
  - Rewrite the Meal card entry: `+`/`−` leads the label line; the name is the toggle and its hit area covers the row; the hover underline; the icons at the end of the name line; the row's height doesn't change with them; the summary at the end of the open body.
  - Rewrite the Meal reactions entry to match this spec: the icons, the chosen member, pending, failure, no chosen member, no members. Add the summary sentence.
  - Iconography: add the heart and the thumbs down as the interface's only icons, SVG line drawings, never emoji. Move `+ −` out of the glyphs at the row's end and into the meal row's label line; the shopping and prep cards keep theirs.
  - Brand words: remove "Liked by", "Disliked by" as `label` words, "Like", "Dislike" and "Choose who you are to react.". Add the summary sentence "Liked by Ana and Ben. Disliked by Chiara." and the icons' accessible names "Like for Ana" and "Dislike for Ana". Keep "Couldn't save. Try again.". Add "Choose who you are to rate meals." to the member selector's words and to its Messages entry.
  - Focus: a focus move the page makes for the user, such as an icon sending them to the member selector, shows the outline even after a pointer click. Scrolling the page for the user is smooth, and instant under `prefers-reduced-motion: reduce`.
  - Button entry: remove `Like` and `Dislike` and the mention of Reaction buttons.
  - Day page order: an open meal ends with who liked and disliked it.
- [Feature 25](025-quiet-member-selector.md): leave it as written. It describes what feature 25 shipped; this spec supersedes its reaction prompt.
- [Feature tracker](../README.md): add feature 27, depending on features 23 and 25.
- No change to the technical design, OpenAPI document, README or MCP guide: no contract changes.

## Acceptance criteria

1. **Icons in the row:** with members, every meal row shows the heart and the thumbs down at the end of the name line, closed and open. With no members, no meal row has icons, an apron, a live region or a summary.
2. **Rating doesn't toggle:** choosing an icon in a closed row rates the meal and leaves it closed; in an open row it leaves it open.
3. **The rest of the row toggles:** a click on the type, a badge, the name, the kcal, `+`/`−` or empty space in the row opens and closes the meal. Enter and Space on the toggle do the same.
4. **Inert apron:** a click in the gap between the icons, or within `space-2` to the left of the heart, neither rates nor toggles.
5. **Set, replace, clear:** with Ana chosen, the heart fills after the server confirms a like; the thumbs down replaces it; choosing the filled icon clears it. Pointer and keyboard both work, and the state survives a reload.
6. **Pending and failure:** during a write, both icons for that meal are disabled and other meals' icons are not. A failed write shows "Couldn't save. Try again." once, keeps the confirmed icon, and the next write clears it. Focus returns to the icon after it re-enables.
7. **No chosen member:** the icons are named "Like" and "Dislike", have no `aria-pressed` and are never filled. Choosing one, by pointer or keyboard, scrolls the member selector into view (smoothly, or at once under `prefers-reduced-motion: reduce`), moves focus to its first name, "Introduce yourself" or "Try again", draws the standard focus outline on that control even after a pointer click, and shows "Choose who you are to rate meals." in the selector's live region. A load error's message and "Try again" stay as they are. Choosing a name replaces the message with "Hi, Ana!". The icon chosen before that is then saved for the chosen member, whether they were chosen by name, "Choose Ana" or an introduction: the latest choice per meal, never a clear, and no request when it is already saved. A reload forgets it. "Choose who you are to react." appears on no page.
8. **Accessible names:** with Ana chosen, the group is "Reaction for Ana" and the icons are "Like for Ana" and "Dislike for Ana" with the right `aria-pressed`. The toggle's accessible name is the meal name, its description includes the type and the kcal, and it exposes `aria-expanded`.
9. **Summary:** an open meal with reactions ends with the sentence, in member order with ", " and " and ", leaving out an empty side. With no reactions there is no sentence. It updates when a write is confirmed.
10. **Row height:** a closed meal row is the same height with and without members, and the icons' boxes stay inside the row. A closed row keeps its label line and name on one line each, with an ellipsis where they don't fit; an open row wraps them.
11. **Leading indicator and hover:** `+`/`−` is the label line's first child and shows `−` when open. With a mouse, pointing at the row underlines the name and turns `+`/`−` `ink`; pointing at the icons doesn't underline the name.
12. **Touch targets:** each icon's button is at least 44px square, and the icons are `space-2` apart.
13. **No old controls:** no page renders `.reaction-groups`, `.reaction-button`, `.reaction-prompt`, and no reaction control shows visible text.
14. **Narrow and themed:** at 320px an 80-character meal name ends in an ellipsis while closed and wraps while open, with no horizontal overflow and the icons on the right. Every state follows the design system in light and dark.

## Verification

- Update the feature 23 browser tests to the icons, the new names and the summary. Keep every behaviour they cover: persistence, per-member values, pointer and keyboard set/change/clear, the pending state, failure, no members, accessible names, 320px, and the prompt's focus handling (loading list, focus moved away).
- Replace `the_collapsed_meal_row_is_unchanged_by_reactions` with tests for criteria 2, 3, 4 and 10.
- Update the `reaction_prompt_*` tests and feature 25's `quiet_member_focus_moves` so an icon, with no member chosen, moves focus into the selector. Update every other browser test that reads `.meal-toggle` or `.meal-indicator` to the new row structure.
- Add browser tests for:
  - an icon in a closed row not opening it, and one in an open row not closing it;
  - clicks in the gap and the apron doing nothing;
  - the row's height with and without members;
  - the hover underline under an emulated mouse;
  - the summary's wording for one, two and three names on each side;
  - the toggle's accessible name and description.
- Screenshot the day page at 375px and 1280px, in light and dark, with: no member chosen, the footer after an icon click with no member chosen, Ana chosen with a like, a pending write, a failed write, and an open meal with a summary. Also screenshot 320px with an 80-character meal name, closed and open. Check them against the design system before asking the user for a visual check.
