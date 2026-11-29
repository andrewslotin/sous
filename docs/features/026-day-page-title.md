# 26. Day page title

## Outcome

A day page's browser title names its day instead of its week: "Meal plan for Wed, Nov 11th" in place of "Meal Plan — 2026 week 46". Tabs, bookmarks and history entries then tell days apart.

Depends on: [13. Day view](013-day-view.md).

## Scope

This feature changes only the HTML `<title>` of the day view and the missing-plan page. Nothing on the page itself changes: the header title, the day heading, the calendar and the footer stay as they are. Routes, statuses, the page data, the API and MCP do not change.

Every other page keeps its title: the invalid week and invalid date pages, the year pages, the household page, the unavailable page and the plain 404 page.

## Title

The title is `Meal plan for <weekday>, <month> <day><suffix>` for the page's displayed date (`displayedDate`):

- **Weekday:** the short English name: Mon, Tue, Wed, Thu, Fri, Sat, Sun.
- **Month:** the short English name, the same as in date ranges: Jan, Feb, Mar, Apr, May, Jun, Jul, Aug, Sep, Oct, Nov, Dec.
- **Day:** the day of the month with no leading zero, followed by its ordinal suffix: "st" after 1, 21 and 31; "nd" after 2 and 22; "rd" after 3 and 23; "th" after every other day, including 11, 12 and 13.
- No year and no week number.
- "Meal plan" is in sentence case, and the title has no full stop.

Examples:

| Displayed date | Title |
| --- | --- |
| 2026-11-01 | Meal plan for Sun, Nov 1st |
| 2026-11-02 | Meal plan for Mon, Nov 2nd |
| 2026-11-03 | Meal plan for Tue, Nov 3rd |
| 2026-11-11 | Meal plan for Wed, Nov 11th |
| 2026-11-12 | Meal plan for Thu, Nov 12th |
| 2026-11-13 | Meal plan for Fri, Nov 13th |
| 2026-11-21 | Meal plan for Sat, Nov 21st |
| 2026-11-22 | Meal plan for Sun, Nov 22nd |
| 2026-11-23 | Meal plan for Mon, Nov 23rd |
| 2026-12-31 | Meal plan for Thu, Dec 31st |

The displayed date follows feature 13's rule, so the title does too:

- At `/<date>`, the date in the path.
- At `/` and `/<year>/<week>`, today in `APP_TIMEZONE` when today is in the week, otherwise the week's Monday.

The day view and the missing-plan page get the same title for the same date, at every status they are served with (200 or 404).

The server writes the title into the HTML response. The browser does not change it: every day change is a navigation, so each page arrives with its own title.

## Documentation

- [Design system](../design-system.md): add the tab title to the date formats in the brand words: `Wed, Nov 11th` (day page title, short weekday and month with an ordinal day), used as "Meal plan for Wed, Nov 11th".
- [Technical design](../technical-design.md): in the paragraph on the displayed date, add that day and missing-plan pages are titled "Meal plan for Wed, Nov 11th" for their displayed date.
- [Feature tracker](../README.md): add feature 26, Planned, depending on feature 13.
- No change to the OpenAPI document, the MCP guide or the README: no contract changes.

## Acceptance criteria

1. `/2026-11-11` is titled "Meal plan for Wed, Nov 11th".
2. Every date in the examples table gives its title, so each suffix rule and the 11–13 exception are covered.
3. `/2026/44` is titled for today while 2026-W44 is the current week, and "Meal plan for Mon, Oct 26th" otherwise. `/2026/1` outside its week is titled "Meal plan for Mon, Dec 29th", the Monday in the previous calendar year.
4. `/` is titled for today in `APP_TIMEZONE`, correctly on both sides of midnight and regardless of the browser's timezone.
5. A missing-plan page at `/`, `/<year>/<week>` and `/<date>` has the same title as a day view of its displayed date would have, and keeps its status.
6. The invalid week, invalid date, year, household, unavailable and plain 404 pages keep their current titles.
7. After the page loads in the browser, `document.title` still equals the server's title.
8. No string "Meal Plan — " followed by a week number remains in any served page.

## Verification

- Add a unit test for the title format that covers all seven weekdays, all twelve months and the days 1, 2, 3, 4, 11, 12, 13, 21, 22, 23 and 31.
- Update the HTTP tests that assert the old week title, with a fixed clock, and add cases for the current week, a past week, the ISO year boundary (`/2026/1`), `/` on both sides of midnight in `APP_TIMEZONE`, and the missing-plan page at each route. Keep the assertions on the other pages' titles.
- Add one browser assertion (`cargo test --test browser -- --ignored`) that `document.title` is the server's title after load on a day page.
- No visual change, so no screenshots are needed.
