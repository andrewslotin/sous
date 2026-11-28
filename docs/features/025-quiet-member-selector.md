# 25. Quiet member selector

## Outcome

The member selector in the footer reads like the rest of the footer: words and links, as quiet as the theme row and the Household link. A chosen member is greeted with "Hi, Ana!" and a "Not Ana?" link. Nothing about who is chosen, how it is stored, or what the API does changes.

Depends on: [22. Household members](022-household-members.md), [23. Meal reactions](023-meal-reactions.md).

## Scope

This feature changes only how the browser's member selector looks, what it says and where focus goes. It replaces the selector's square Buttons and Text field with footer words and links, matching the design system's Member selector.

It does not change `/api/members`, the `household_members` table, the `sous-member` local-storage key, the reconciliation of a saved ID, the reaction routes, MCP, or any other page part. Meal reactions keep their Buttons and their prompt "Choose who you are to react.". Feature 22's trust model is unchanged: the choice is a local convenience, not a login.

## Behaviour

The selector keeps feature 22's states and adds no new ones. "Ana" below stands for the member's display name.

### Unselected

- A group labelled "You are" (`label` type), then each member's display name as a word button, then a middle dot, then the link "Introduce yourself".
- With no members there is no group and no dot: "Introduce yourself" stands alone, with no text in place of the names.
- Choosing a name selects that member, as feature 22 does now.

### Selected

- One centred line: "Hi, ", the name, "!", then the link "Not Ana?". The line wraps; a long name wraps inside the column.
- "Not Ana?" brings back the unselected view and keeps the choice until another is made, as feature 22 does now. In that view the current member's name shows as chosen.
- "Introduce yourself" is not shown in the selected view; it is reached through "Not Ana?".

### Introducing

- "Introduce yourself" gives way to a second row below the names: the label "Your name", a single-line field, then the links "Add" and "Cancel".
- "Add", or Enter in the field, submits the name. "Add" replaces "Add and choose"; the result is the same: a new member is added and chosen.
- Cancel, or Escape in the field, closes the form, clears the field and any message, and moves focus to "Introduce yourself". Neither works while a request is in flight.

### Messages

The selector's one polite live region holds one message at a time. An action in a message is an inline link after the text, not a Button below it:

- After a choice, an introduction or "Choose Ana": "Hi, Ana!", read out but visually hidden, since the greeting line shows it.
- A taken name: "That name is already in use." followed by the link "Choose Ana".
- A failed add: "Couldn't add your name. Try again." (no link).
- A failed list load: "Couldn't load household members." followed by the link "Try again", which retries the load. Only "Try again" is the link; the sentence before it is plain text.

### While a request is in flight

Every name and link in the selector is disabled. Disabled words are `ink-faint` with no hover, except the current member's name, which stays `ink`.

### Focus

- After a choice, "Choose Ana" or a successful Add: to "Not Ana?".
- After "Not Ana?": to the current member's name.
- When the form opens: to the field.
- When Cancel or Escape closes it: to "Introduce yourself".
- The meal reactions prompt "Choose who you are to react." moves focus to the first name, or to "Introduce yourself", or to "Try again", whichever exists first, and scrolls the selector into view. This is feature 23's behaviour with the new controls.

## Interface and visual treatment

Use only existing tokens. The selector carries no primary colour, no shape, and no Buttons.

- **Section:** keep the `<section aria-label="Household member">`, centred, in the same footer position: between the Household link and the theme row, and the footer's first child on the household page.
- **Text:** everything is `small` (14px/20px) and wraps anywhere, so an 80-character name never overflows at 320px.
- **Names:** they look like the theme options. Each is `ink-muted`, `space-4` apart, and turns `ink` on hover. The current member is `ink` with a solid 1.5px `ink` underline at a 5px offset, exactly like the chosen theme option. The names wrap with `space-2` between lines.
- **Name semantics:** the names are native `<button>`s with `aria-pressed` (true for the current member), in a `role="group"` labelled by "You are". They must not be radios: arrow keys in a radio group choose a member, and choosing shows the greeting at once. Each button's accessible name is the display name.
- **Links:** "Introduce yourself", "Not Ana?", "Add", "Cancel", "Choose Ana" and "Try again" are link-styled buttons, like the Household footer link: `ink-muted`, underlined in `line-strong`, `ink` with a `currentColor` underline on hover, and the standard `focus` outline.
- **Greeting:** "Hi, " and "!" are `ink-muted`; the name is `ink`.
- **Dot:** the middle dot is `ink-muted` and `aria-hidden`.
- **Layout:** the names, dot and "Introduce yourself" form one centred row, `space-4` apart, from a footer width of 376px. This uses the footer's existing container query, the same one the day-page footer row uses. Below that width they stack, `space-3` apart, and the dot hides.
- **Form:** the form row sits `space-3` below the names, wraps, and is centred, with `space-4` between its parts and `space-2` between wrapped lines.
  - The field is 12em wide at most and never wider than the column. It has `small` `ink` text, no fill, square corners, `space-1` vertical padding, and only a 1px `line-strong` rule under it that turns `ink` on focus. It also shows the standard `focus` outline on keyboard focus.
  - "Add" and "Cancel" are `space-4` apart.
- **Messages:** `small` `ink-muted`, `space-3` below the rest when there is one; the live region takes no space when empty.
- **Exclamation mark:** "Hi, Ana!" is the app's one exclamation mark. Every other message keeps its full stop.

## Documentation

- [Design system](../design-system.md):
  - Rewrite the Member selector entry to match this spec.
  - In the brand words, change the member selector's strings to "You are", "Hi, Ana!" with "Not Ana?", "Introduce yourself", "Your name", "Add", "Cancel", "That name is already in use." with "Choose Ana", "Couldn't add your name. Try again." and "Couldn't load household members." with "Try again". Note the one exclamation mark.
  - Remove the member selector's words from the Button entry: the selector uses no Buttons.
  - Add member-selector words to `ink-faint`'s uses (disabled only), in both the Ink rule and the token table.
  - Add `YOU ARE` and `YOUR NAME` to the `label` uses.
  - Update the meal reactions prompt's focus target ("the first name").
- [Feature tracker](../README.md): add feature 25, depending on features 22 and 23.
- No change to the technical design, OpenAPI document, README or MCP guide: no contract changes.

## Acceptance criteria

1. **Unselected:** with members and no choice, the footer shows "You are", the names, a middle dot and "Introduce yourself" on one centred line at 1280px, and stacked with no dot at 375px. With no members it shows only "Introduce yourself".
2. **Selected:** choosing a name shows "Hi, Ana! Not Ana?" with the name in `ink`, announces "Hi, Ana!" once, and moves focus to "Not Ana?". The choice persists across reloads exactly as before.
3. **Not Ana?:** it shows the names with Ana pressed and focused. Choosing another name replaces the choice; nothing clears it.
4. **Keyboard:** the names are reachable with Tab and chosen with Enter or Space. Arrow keys never change the choice.
5. **Introducing:** "Introduce yourself" opens the "Your name" form with focus in the field. "Add" or Enter adds and chooses the member, with focus on "Not Ana?". Cancel or Escape closes the form, clears it, and focuses "Introduce yourself".
6. **Taken name:** a taken name shows "That name is already in use." with the link "Choose Ana", which chooses Ana.
7. **Errors:** a failed add shows "Couldn't add your name. Try again.". A failed list load shows "Couldn't load household members." with only "Try again" as a link, and "Try again" retries.
8. **In flight:** while a request is in flight, every name and link is disabled and `ink-faint`, the current name stays `ink`, and Cancel and Escape do nothing.
9. **No Buttons:** the selector renders no `.button`, no Text field box, no primary colour and no shape. "Choose who you are" and "Add and choose" no longer appear on any page; "Choose who you are to react." stays.
10. **Reaction prompt:** "Choose who you are to react." still moves focus into the selector and scrolls it into view.
11. **Narrow and themed:** at 320px an 80-character name wraps inside the column in every state, with no horizontal overflow. Every state follows the design system in light and dark.

## Verification

- Update the existing feature 22 and 23 browser tests to the new words, controls and focus targets. Keep every behaviour they cover: persistence, reconciliation, storage unavailable, duplicate names, add and load failures with retry, busy state, no navigation, and the member not being sent with other requests.
- Add browser tests for:
  - the "Hi, Ana!" greeting and its single announcement;
  - "Not Ana?" with the current name pressed;
  - arrow keys not changing the choice;
  - each focus move above;
  - the load error with only "Try again" as a link;
  - the absence of `.button` inside the selector.
- Screenshot the day page and the household page at 375px and 1280px, in light and dark, in four states: unselected, selected, introducing with a taken name, and load error. Also screenshot 320px with an 80-character name. Check them against the design system before asking the user for a visual check.
