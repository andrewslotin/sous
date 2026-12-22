# 30. Today's menu on a TRMNL display

## Outcome

A [TRMNL](https://trmnl.com) ePaper display shows what the household eats today: breakfast, lunch and dinner, set like a menu in a good restaurant. Sous sends the menu to a TRMNL private plugin whenever it changes, so the display works while Sous stays on a private network.

Depends on: [5. Read API and service verification](005-read-api.md), [9. Docker image and CI](009-docker-image.md).

## Scope

- A background task in the `sous` binary that sends today's menu to a TRMNL webhook. It is off until a webhook URL is configured.
- One environment variable: the webhook URL.
- Liquid templates for the four TRMNL layouts, kept in the repository and pasted into the plugin by hand.
- A setup guide.

It does not change the pages, the JSON API, the MCP tools or the database schema.

## Why a webhook

TRMNL's servers render the screen, and the display fetches the finished image. A private plugin gets its data in one of two ways:

1. **Webhook: Sous sends the data to TRMNL (chosen).** It needs only an outbound HTTPS connection.
2. **Polling: TRMNL fetches the data from Sous.** It needs a public address. Sous has no authentication, so it must not have one. Rejected.

## Behaviour

### Configuration

| Variable | Default | Purpose |
| --- | --- | --- |
| `SOUS_TRMNL_WEBHOOK_URL` | unset: off | Webhook URL of the TRMNL private plugin |

- An unset or empty URL turns the feature off. Sous then makes no outbound connection.
- The URL must be absolute, with the scheme `https` or `http`. `http` is there for tests and local servers; the guide shows only `https`.
- An invalid URL stops startup with an error that names the variable. `APP_TIMEZONE` behaves the same way today.
- There is no refresh rate to set in Sous. How often the display wakes up is a setting in TRMNL.
- **The URL is a secret.** Anyone who has it can change what the display shows. It must never appear in a log line or an error message, including errors from the HTTP client, which often contain the URL.

### Sending

Sous keeps the last menu that TRMNL accepted, with its date, in memory. A background task sends today's menu in three cases:

1. **At startup:** nothing has been accepted yet. Startup does not wait for the send.
2. **After a plan is saved:** a successful `save_week` wakes the task, which builds today's menu again and sends it only if it differs from the last accepted one. Saving another week, or another day of this week, sends nothing.
3. **When the date changes:** every 5 minutes the task compares today's date with the date of the last accepted menu, and sends if they differ. If they are the same, it does not read the database.

The record of the last accepted menu is updated only after TRMNL accepts a send, so a failed send at startup or on a new day is tried again at the next 5 minute check. After a save, the record already has today's date, and the check would see nothing to do. A failed send or database read therefore clears the record, so that case is tried again too.

- Today comes from the same clock as the pages, in `APP_TIMEZONE`.
- Each send reads the plan again, so a retry carries the latest menu.
- `save_week` neither waits for the send nor reports its result.
- Sends never overlap. Saves that arrive during a send lead to one more comparison after it.
- A send is a `POST` with a JSON body. It times out after 10 seconds. It does not follow redirects, because the URL is a secret.
- Any 2xx answer means accepted, logged at `debug`. Anything else is a failure, logged at `error` with the status or the kind of error.
- If the database read fails, Sous logs the error and sends nothing. A failure must never look like a day without meals.
- The task must not delay shutdown. `sous migrate` sends nothing.

Sending only changes suits [TRMNL's rules](https://docs.trmnl.com/go/private-plugins/webhooks): it renders new data right away if the plugin hasn't refreshed in the last 15 minutes, and otherwise at the next scheduled refresh. It accepts 12 updates an hour and answers 429 beyond that, which Sous treats like any other failure.

### Data

```json
{
  "merge_variables": {
    "weekday": "Wednesday",
    "date": "November 11",
    "short_date": "Wed, Nov 11th",
    "meals": [
      { "type": "Breakfast", "dishes": ["Shakshuka with feta and parsley"] },
      { "type": "Dinner", "dishes": ["Käsespätzle with Crispy Onions", "Cucumber Salad with Dill"] }
    ]
  }
}
```

- `short_date` is the same date with a short weekday and month and an ordinal day, as in the web interface's day page title.
- `meals` holds breakfast, lunch and dinner, in that order. A meal that isn't planned is left out, as in Sous.
- `dishes` holds the full names of the meals of that type, in plan order.
- Snacks are left out. So are descriptions, nutrition, recipes, prep, shopping, members and reactions: nothing beyond the date and the dish names leaves Sous.
- If the day has no breakfast, lunch or dinner, or the week has no plan, `meals` is an empty array.

TRMNL accepts at most 5 KB per update, which is far more than a day's names need. It refuses a larger update, and Sous logs that as a failure like any other.

### HTTPS from a scratch image

This is the first outbound connection Sous makes, and the Docker image has no CA certificates. The root certificates must be compiled into the binary; a client that reads the system's trust store fails in the image. The client must also build in the Alpine builder stage for both platforms and leave the binary statically linked. Prefer a client and TLS stack that are already in `Cargo.lock`.

## Screens

The templates live in `trmnl/`: `shared.liquid`, `full.liquid`, `half_horizontal.liquid`, `half_vertical.liquid` and `quadrant.liquid`, one for each tab of TRMNL's Markup Editor. They target the original 800 × 480 display, which has black and white pixels only. The [design system](../design-system.md) covers the web interface and does not apply here.

### Look

- Black on white, left-aligned, set in Jost. Only the message for an empty day differs, see Text. No rules or borders, and no icons apart from the title bar's. A sans-serif from TRMNL's framework is the fallback.
- Half horizontal, half vertical and quadrant end with TRMNL's framework title bar: icons8's chef hat (`https://img.icons8.com/chef-hat`, a black line drawing), then "Menu for Wed, Nov 11th" from `short_date`, set in Jost. The framework takes its height off the tile. The full layout has no title bar.
- Each meal is a small bold label in spaced capitals (`BREAKFAST`) with its dishes in regular weight. Labels sit above the dishes, except in half horizontal, where they form a 130 px column on the left.
- The full layout shows the date in a 200 px column on the left: the weekday in bold, the date under it, both at 24 px. The other layouts show it in the title bar.
- The meals stack from the top with a fixed gap, however many there are. Free space stays at the bottom. The gap shrinks only when long names need the room.

| Layout | Tile, px | Label | Dish / line height | Padding | Gap between meals | Dishes per meal |
| --- | --- | --- | --- | --- | --- | --- |
| Full | 780 × 460 | 15 | 30 / 34 | 14 | 32 | 2 |
| Half horizontal | 780 × 225 | 14 | 25 / 28 | 12 18 14 | 22 | 1 |
| Half vertical | 385 × 460 | 14 | 26 / 29 | 16 18 18 | 28 | 1 |
| Quadrant | 385 × 225 | 12 | 18 / 21 | 11 14 12 | 16 | 1 |

### Text

- Names are shown in full. They wrap, with balanced lines, and are never shortened with an ellipsis.
- Each dish starts on its own line. When a meal has more dishes than the layout shows, "+1 more" (or "+2 more", and so on) follows the last one shown, in regular weight.
- When `meals` is empty, the screen says "No meals planned for today.", centred in the tile both ways, in grey (`#666666`, which the display dithers). The size is 24 px in full, 22 px in both halves and 16 px in the quadrant. The full layout keeps the date in its corner.
- Names are escaped, so `&` and `<` show as typed.

The sizes hold three meals with one dish each, with names of about 80 characters, in every layout. Text beyond that can run past the bottom of the tile. This is accepted.

## Known limits

Sous can't wake the display. A new menu shows up when the display next checks in with TRMNL.

If Sous stops or loses its connection, the display keeps the last menu it received. Every layout shows the menu's date, so an old menu shows its own date, not today's.

A change made to the database outside Sous, such as a restored backup, is sent at the next save, date change or restart.

## Documentation

- New guide, `docs/trmnl.md`: create the private plugin with the webhook strategy (TRMNL requires the Developer edition for this), paste the templates, set the variable, and check that the menu arrives. Explain how to set the display's refresh rate in TRMNL and what it costs in battery life, that "Wait for the next update" makes a display with a single playlist item follow the plugin's refresh rate instead, and that the display's button makes it check in at once. Include sample data for trying the templates in the editor. Say what is sent to TRMNL, that the URL is a secret, and describe the known limits.
- [README](../../README.md): add the variable to the configuration table and link the guide.
- [Technical design](../technical-design.md): add the outbound connection to the architecture, and say that it is off by default.
- [Feature 9](009-docker-image.md) says the service makes no outbound TLS connections. Leave it as written: it describes what shipped, and this spec supersedes that sentence.

All examples use made-up dishes and a placeholder URL.

## Out of scope

- Snacks, prep, shopping, nutrition and other days.
- A configurable refresh rate in Sous.
- Publishing the plugin in TRMNL's public directory.
- Other display sizes, dark mode and languages other than English.
- A settings page: configuration stays in the environment.

## Acceptance criteria

1. **Off by default:** with no webhook URL, or an empty one, Sous starts as today and makes no outbound connection, also after a save.
2. **First send:** with a URL set, one `POST` with `Content-Type: application/json` and the body above arrives shortly after startup.
3. **Push on save:** a `save_week` that changes today's breakfast, lunch or dinner leads to one send with the new menu, without waiting for the 5 minute check. One that leaves today's menu as it was sends nothing.
4. **Invalid URL:** a URL that is relative or has another scheme stops startup with an error that names the variable. The error does not contain the URL.
5. **Meals:** breakfast, lunch and dinner arrive in that order, whatever their order in the plan. Two dinners arrive as two dishes in plan order. A snack is not sent.
6. **Gaps:** a meal that isn't planned has no entry. A day with only a snack, a day without meals and a week without a plan all send an empty `meals`.
7. **New day:** the first check after midnight in `APP_TIMEZONE` sends the new day's menu, once. Checks on the same day send nothing.
8. **Saves during a send:** a plan saved while a send is waiting for an answer is sent after it. The last menu sent is always the current one.
9. **Failures:** after a 403, 422, 429 or 500, a refused connection or a timeout, Sous logs one error, keeps serving pages and sends the current menu at the next check, on the same day too. A redirect is not followed and counts as a failure. `save_week` succeeds whatever the send does.
10. **Database failure:** when the read fails, nothing is sent, the error is logged, and the next check tries again.
11. **Secret:** no log line that Sous writes, at any level, contains the URL, whether the send succeeds or fails.
12. **Shutdown:** SIGTERM while a send is waiting for an answer still exits with status 0 within 5 seconds.
13. **Docker:** from the `scratch` image, a send to TRMNL succeeds over HTTPS, and the binary is still statically linked.
14. **Screens:** each of the four layouts matches this spec for a full day, three names of about 80 characters, two dinner dishes, no lunch, and nothing planned. No name is cut off, and Jost is used.

## Verification

- Unit tests for reading the variable and for building the body from a day's meals.
- Integration tests with a temporary database, a clock the test can move and a local HTTP server that records requests, for criteria 1 to 3 and 5 to 11. Pass a short check interval directly to the task. Extend the existing shutdown test for criterion 12. No test contacts TRMNL.
- Run `cargo test`.
- Ask the user to check criteria 13 and 14 with their own plugin: paste the templates into the Markup Editor, preview the sample data in each layout, then set the variable and look at the display.
