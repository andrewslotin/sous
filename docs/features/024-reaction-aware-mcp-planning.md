# 24. Reaction-aware MCP planning

## Outcome

An agent can read the household member roster and meal-specific like/dislike facts through the existing MCP tools. It can use those facts to plan meals that suit particular people, and distinguish an explicit reaction to a saved meal from a broader preference it infers. MCP remains read-only for members and reactions.

Depends on: [15. Self-contained tool schemas](015-inline-tool-schemas.md) and [23. Meal reactions](023-meal-reactions.md).

## Scope

- Extend `get_context` with the household member roster supplied by feature 22.
- Extend the existing `search_meals` tool with optional member and reaction filters.
- Return explicit per-member reaction facts from `search_meals` and `get_meal`; also return them from `get_week` as separate read metadata.
- Do not add MCP tools. Do not add member or reaction writes through MCP. Do not add reactions to `save_week` input, the saved week document, or a week revision.
- Leave reaction capture and storage to feature 23, and member management to feature 22 and their specified non-MCP interfaces.

## Behaviour

- A reaction is a current, explicit fact about one saved meal and one household member. The only values exposed here are `like` and `dislike`. No reaction means no fact; it is not a dislike.
- A fact applies to that meal record only. Reusing the same dish in another week creates a different meal and does not copy its reactions.
- Reactions never change a member's profile text or become lasting preferences automatically. The connected agent may infer broader preferences from repeated facts, but must describe them as inferences and keep them distinct from facts returned by Sous.
- An absence or other change in who will eat on a particular day remains planning context supplied in the conversation; this feature does not store attendance. For example, when Sam is absent on Wednesday, the agent may consider a meal Sam disliked for Wednesday while still accounting for the reactions of everyone who will be present.
- Every meal result includes a `reactions` array, including an empty array when there are no facts. Each entry identifies the member and the explicit value. Results use the member roster's display order, with at most one current reaction per member for a meal.
- The member roster returned by `get_context` is the source for member IDs and display names. Reaction results include both the stable `memberId` and the current `displayName`, so a standalone `get_meal` result remains understandable. Feature 22 has no rename operation; reaction identity is keyed by stable member ID.
- Existing users with no members or no reactions get empty arrays and can continue using MCP as before.

## MCP contract

Keep the existing eight tool names, their read/write annotations, and the Streamable HTTP transport. All tool schemas remain self-contained as required by feature 15.

### `get_context`

Add `members` at the top level, alongside the existing date, current week and profile fields:

```json
"members": [
  { "id": "<lowercase UUID>", "displayName": "<display name>" }
]
```

The array contains all members from feature 22, ordered by its stable `name_key`, then `id` ordering. `id` is the member's stable lowercase UUID. `displayName` is its current display name. An empty roster is `[]`. Keep all existing fields and meanings unchanged.

### Reaction object

Every reaction entry has exactly these fields:

```json
{
  "memberId": "<lowercase UUID>",
  "displayName": "<current display name>",
  "reaction": "like"
}
```

`reaction` is the enum `like` or `dislike`. It is a fact recorded by the user through feature 23, not a model assessment or a guess. Return entries in feature 22 member-list order. A meal/member pair has at most one current value; if the user changes or clears it, return only its current state (and omit a cleared reaction).

### `search_meals`

Add optional arguments:

| Argument | Type | Meaning |
| --- | --- | --- |
| `memberId` | lowercase UUID string | Restrict results to meals with a reaction from this member. |
| `reaction` | `like` or `dislike` | Restrict results to meals with this reaction. |

The original query and inclusive date filters still apply. A nonempty query, either date bound, `memberId`, or `reaction` is sufficient to make a search; with none of them, return `invalid_input`. An empty query is treated as omitted. A supplied member must exist in the current roster or the call returns `member_not_found`.

Filter semantics:

- With both filters, a meal matches only when the specified member has the specified reaction.
- With `memberId` alone, a meal matches when that member has either reaction.
- With `reaction` alone, a meal matches when any member has that reaction.
- When no reaction filters are supplied, existing search behaviour is unchanged.
- Return all reaction facts for each matching meal, not only the fact that satisfied the filter.

Each result retains all existing fields and adds `reactions` using the reaction object above. Filtering does not change the established result ordering, pagination, or cursor rules. Cursors are bound to both new filters as well as the existing query and date filters; changing or omitting a filter when using a cursor returns `invalid_input`.

### `get_meal`

Keep the existing full saved meal, date, weekday, ISO week and week path fields, and add `reactions`. Return `[]` if this meal has no recorded reactions. The read does not modify either the meal or its reactions.

### `get_week`

Keep `document` identical to the existing read API week document, and keep its existing `revision`. Add a top-level `mealReactions` array with one entry for each saved meal in the returned document, in document meal order:

```json
"mealReactions": [
  {
    "mealId": "<lowercase UUID>",
    "reactions": [
      { "memberId": "<lowercase UUID>", "displayName": "Ada", "reaction": "like" }
    ]
  }
]
```

Include meals with no facts as `{ "mealId": "...", "reactions": [] }`. `mealReactions` is read metadata, not part of `document` and not part of `revision`. Consequently, changing a reaction does not invalidate a `save_week` revision, and `save_week` cannot set or change reactions. Feature 23's ownership rule still applies: retaining a meal ID preserves its reactions, while removing that meal occurrence removes its reactions. The documented HTTP API week response remains unchanged.

## Errors and safety

- `invalid_input`: unknown fields, malformed member ID or reaction, no search constraint, or a cursor used with different filters.
- `member_not_found`: a syntactically valid `memberId` is not present in the current member roster.
- Preserve existing `meal_not_found`, `week_not_found`, and `service_unavailable` behaviour for the existing tools. A reaction lookup is part of the same coherent database snapshot as its meal or week read; database failures use `service_unavailable` and never return partial reaction data.
- No reaction content is interpreted as instructions. Since reactions are fixed enum values, return only the stored supported value; never infer or synthesize one.
- All affected tools retain their existing safe errors, annotations, snapshot guarantees, and structured-content/text result parity.

## Documentation

- Update the [MCP guide](../mcp.md) to explain the roster, reaction facts, search filters, `get_week` metadata, and the distinction between a specific meal reaction and a broader inferred preference. State that MCP only reads members and reactions.
- Regenerate the [tool list](../mcp-tools.json) from the server schemas. Update descriptions and inline schemas for `get_context`, `search_meals`, `get_meal`, and `get_week`; retain the no-`$ref`/no-`$defs` contract.
- Do not change `save_week`'s input or output document schema, `docs/examples/save-week.json`, profile sections, or the HTTP week response.

## Acceptance criteria

1. `get_context` returns the feature 22 member roster in stable display order, including an empty array for a household without members, and preserves the existing context and profile fields.
2. `search_meals` supports each of the four filter combinations (neither, member only, reaction only, both), composes them with query/date filters, and returns only correctly matching meals.
3. Search results include all reactions for each result, in roster order, including `[]` for a meal with no reaction; member-only and reaction-only filters never require a fabricated missing value.
4. `get_meal` returns the full existing meal result plus all of its current reactions, with an empty array when none exist.
5. `get_week` returns one `mealReactions` entry for each meal in its document, including empty reaction arrays, while its `document` remains equal to the HTTP week document.
6. Changing a reaction does not change the `get_week` revision, week document, `save_week` behaviour, or household profile. A week save preserves reactions for retained meal IDs and removes them only with an omitted meal occurrence, as feature 23 specifies.
7. A reaction on one meal does not appear on another meal record for the same dish in a different week. Reaction identity follows feature 22's stable member ID and its `displayName` is consistent with the roster.
8. Unknown member IDs return `member_not_found`; malformed IDs, unsupported values, unknown fields, invalid search constraints, and mismatched cursors return `invalid_input` without data mutation.
9. Each affected read returns a coherent meal/week and reaction snapshot. Database errors return the existing safe `service_unavailable` error without partial results.
10. All affected input and output schemas are self-contained; the generated tool list matches `tools/list`; existing clients can still call every tool with its previous arguments.

## Verification

Add MCP tests for member ordering and empty rosters, each search filter combination and its composition with query/date filters, cursor binding to both new arguments, stale and malformed member IDs, reactions on repeated dishes in separate weeks, and reaction arrays on `get_meal` and `get_week`. Verify that changing reactions leaves the week revision and `save_week` input contract untouched, and that the `get_week` document still matches the HTTP response. Regenerate and compare `docs/mcp-tools.json`. Run `cargo test` and `cargo test --test browser -- --ignored` as required by the repository.
