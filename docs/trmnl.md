# Today's menu on a TRMNL display

## What it does

A [TRMNL](https://trmnl.com) ePaper display can show what the household eats today: breakfast, lunch and dinner, with the
names of the dishes. Sous sends the menu to a TRMNL private plugin whenever it changes. TRMNL's servers draw the screen and
the display fetches the finished image, so Sous can stay on a private network. It needs only an outbound HTTPS connection.

The feature is off until you set a webhook URL. This guide covers the setup. The design is in
[feature 30](features/030-trmnl-menu.md).

## What you need

- A TRMNL display with the Developer Edition add-on. TRMNL requires it for webhook plugins.
- Sous, running somewhere that can open HTTPS connections to the internet.
- A way to restart Sous after you set the variable.

## Create the plugin

1. In TRMNL, open the Plugins tab and search for "Private Plugin".
2. Set a name, for example "Sous".
3. Choose the strategy "Webhook".
4. Save, at the top right.

After the first save, the "Webhook URL" field shows the URL of the plugin. It looks like this:

```text
https://trmnl.com/api/custom_plugins/00000000-0000-0000-0000-000000000000
```

Keep it for the step "Set the variable". It is a secret, see [The URL is a secret](#the-url-is-a-secret).

## Paste the templates

On the plugin's page, choose "Edit Markup". The Markup Editor has the tabs Full, Half Horizontal, Half Vertical, Quadrant
and Shared, with a live preview. Paste one template into each tab:

| Tab | Template |
| --- | --- |
| Full | [full.liquid](../trmnl/full.liquid) |
| Half Horizontal | [half_horizontal.liquid](../trmnl/half_horizontal.liquid) |
| Half Vertical | [half_vertical.liquid](../trmnl/half_vertical.liquid) |
| Quadrant | [quadrant.liquid](../trmnl/quadrant.liquid) |
| Shared | [shared.liquid](../trmnl/shared.liquid) |

The Shared tab holds the styles and the part that lists the meals. The other four tabs use it. Save the markup.

The templates are for the original 800 × 480 display, which shows black and white pixels only. They use the Jost font,
which is loaded from Google Fonts. If the font can't load, a sans-serif from TRMNL's framework takes its place. The
title bar of the half and quadrant layouts shows a chef hat icon, which is loaded from [icons8](https://icons8.com).

## Set the variable

Set `SOUS_TRMNL_WEBHOOK_URL` to the plugin's webhook URL and restart Sous.

```sh
SOUS_TRMNL_WEBHOOK_URL=https://trmnl.com/api/custom_plugins/00000000-0000-0000-0000-000000000000 sous
```

With Docker:

```sh
docker run -d --name sous -p 3000:3000 -v sous-data:/data \
  -e SOUS_TRMNL_WEBHOOK_URL=https://trmnl.com/api/custom_plugins/00000000-0000-0000-0000-000000000000 \
  sous
```

An unset or empty variable turns the feature off. Sous then makes no outbound connection. A URL that is not an absolute
`https` or `http` URL stops startup with an error that names the variable. The error does not contain the value.

## Check that the menu arrives

Sous sends the menu shortly after it starts. Startup does not wait for the send. To see an accepted send in the log,
start Sous with `RUST_LOG=sous=debug`. Without it, Sous logs only failures, at `error`.

A failed send logs one `error` line with the status or the kind of error. In the log, you may see these statuses from TRMNL:

- **403:** the account has no device with the Developer Edition.
- **422:** TRMNL refused the payload.
- **429:** more than 12 updates in an hour.

Any other status, a refused connection or a timeout is a failure too. Sous keeps serving pages and sends the current menu
at the next check, which runs every 5 minutes. A redirect is not followed and counts as a failure.

Then look at the plugin in TRMNL. The display shows the new menu when it next checks in, see
[Refresh rate and battery](#refresh-rate-and-battery).

## Try the templates with sample data

You can check each layout without waiting for a real menu. Save one of the samples below as `sample.json` and send it to
the webhook:

```sh
curl -H 'Content-Type: application/json' -d @sample.json \
  https://trmnl.com/api/custom_plugins/00000000-0000-0000-0000-000000000000
```

Then open the plugin's Markup Editor and look at the preview in each tab.

A sample replaces the real menu on the display, and Sous does not know this. To send the real menu again, restart Sous.
TRMNL accepts 12 updates an hour, so don't send many samples in a row.

A full day:

```json
{
  "merge_variables": {
    "weekday": "Wednesday",
    "date": "November 11",
    "short_date": "Wed, Nov 11th",
    "meals": [
      { "type": "Breakfast", "dishes": ["Shakshuka with feta and parsley"] },
      { "type": "Lunch", "dishes": ["Lentil Soup with Lemon"] },
      { "type": "Dinner", "dishes": ["Käsespätzle with Crispy Onions"] }
    ]
  }
}
```

Three names of about 80 characters:

```json
{
  "merge_variables": {
    "weekday": "Wednesday",
    "date": "November 11",
    "short_date": "Wed, Nov 11th",
    "meals": [
      { "type": "Breakfast", "dishes": ["Slow-Roasted Tomato and White Bean Stew with Garlic Toast and Lemon Gremolata"] },
      { "type": "Lunch", "dishes": ["Roasted Pumpkin Soup with Toasted Pumpkin Seeds, Sourdough Croutons and Chive Oil"] },
      { "type": "Dinner", "dishes": ["Braised Chickpea and Spinach Curry with Coconut Rice, Pickled Onions and Mango Chutney"] }
    ]
  }
}
```

Two dinner dishes, and no lunch:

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

Nothing planned:

```json
{
  "merge_variables": {
    "weekday": "Wednesday",
    "date": "November 11",
    "short_date": "Wed, Nov 11th",
    "meals": []
  }
}
```

## Refresh rate and battery

Sous can't wake the display. A new menu shows up when the display next checks in with TRMNL. Sous has no setting for
this: how often the display wakes up is a setting in TRMNL.

- **Refresh rate:** in the device settings, under "Battery & Sleep". 5 minutes is the minimum, and the rate is
  approximate. A shorter interval wakes the display more often and drains the battery faster. TRMNL publishes no battery
  figures that we found, so this guide gives none.
- **Wait for the next update:** in the device settings, under "Battery & Sleep", then "Advanced". It is on by default. It
  applies only to a playlist with a single item. Then the display follows the plugin's refresh rate instead of the
  device's, and waits 2 hours at most.
- **The button:** pressing the device's button makes it check in now.

TRMNL renders new data right away if the plugin hasn't refreshed in the last 15 minutes and no refresh is queued. Otherwise it
renders the data at the next scheduled refresh.

## What is sent

Sous sends a `POST` with a JSON body to the webhook URL. It sends nothing else to TRMNL. Here is an example body:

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

- `short_date` is the same date in short form. The title bar of the half and quadrant layouts shows it as
  "Menu for Wed, Nov 11th".
- `meals` holds breakfast, lunch and dinner, in that order. A meal that isn't planned is left out.
- `dishes` holds the full names of the meals of that type, in plan order.
- If the day has no breakfast, lunch or dinner, or the week has no plan, `meals` is an empty array.

Sous does not send snacks, descriptions, nutrition, recipes, prep, shopping, members or reactions. Nothing beyond the date
and the dish names leaves Sous.

Sous sends today's menu in three cases:

1. **At startup.**
2. **After a plan is saved,** if today's menu is now different from the last one TRMNL accepted. Saving another week, or
   another day of this week, sends nothing.
3. **When the date changes.** Every 5 minutes Sous compares today's date with the date of the last accepted menu. Today
   comes from `APP_TIMEZONE`.

A save never waits for the send and never fails because of it.

TRMNL accepts at most 5 KB per update, which is far more than a day's names need.

## The URL is a secret

Anyone who has the webhook URL can change what the display shows. Keep it out of shared files, chats and screenshots.
Sous never writes it to a log, at any level, and its error messages do not contain it. It does not follow redirects, so the
URL goes only to the host you configured.

## Known limits

- Sous can't wake the display. A new menu shows up when the display next checks in with TRMNL.
- If Sous stops or loses its connection, the display keeps the last menu it received. Every layout shows the menu's date,
  so an old menu shows its own date, not today's.
- A change made to the database outside Sous, such as a restored backup, is sent at the next save, date change or restart.
- Every layout has room for three meals with one dish each and names of about 80 characters. Longer text can run past the
  bottom of the tile.
