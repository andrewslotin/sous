# 28. Writes from the address the page loads from

## Outcome

A page that loads from an address of the machine can save its own changes. Opened at `http://192.168.1.20:3000`, the household page saves, the member form adds a member, and the meal rows take reactions, as they do at `http://127.0.0.1:3000`. Today every write from the LAN address fails with 403 `forbidden`.

Depends on: [17. Household profile](017-household-profile.md), [22. Household members](022-household-members.md), [23. Meal reactions](023-meal-reactions.md).

## Scope

This is a bug fix. It changes one rule: which `Host` values the browser's HTTP writes accept while `SOUS_MCP_ALLOWED_HOSTS` is unset. It also adds a README section on reaching Sous from other machines on the LAN. It covers `PUT /api/profile/{key}`, `POST /api/members`, and `PUT` and `DELETE` `/api/meals/{mealId}/reactions/{memberId}`. All four use `request_allowed`.

It does not change `/mcp`, which keeps rmcp's own check and `SOUS_MCP_ALLOWED_HOSTS` as it is. A client on another machine still lists the address in `SOUS_MCP_ALLOWED_HOSTS`. It does not change the `Origin` rule, the media type rule, the body limit, the response codes, the order of checks, the routes, the pages or the browser code. Sous still has no authentication and still sends no CORS headers.

## The cause

The write routes require the request's `Host` to be in `SOUS_MCP_ALLOWED_HOSTS`. The default is `localhost,127.0.0.1,::1`. A page loaded from `192.168.1.20:3000` sends `Host: 192.168.1.20:3000` and `Origin: http://192.168.1.20:3000`. The `Origin` is right, but the `Host` is not in the list, so the route answers 403.

The list exists to stop DNS rebinding. A hostile site points its own name at the machine. Its page then sends requests whose `Origin` equals their `Host`, both being the attacker's name. So "the `Origin` equals the `Host`" is not enough, and the `Host` check must stay.

## Options

1. **Accept any IP literal as `Host`, in addition to the default names (chosen).** A rebinding attack needs a hostname: the browser resolves a name, and the page's `Host` is that name. A page whose address bar shows an IP literal was not reached by name, so there is nothing to rebind. The check is one parse, needs no knowledge of the machine's interfaces, and works for every address the machine has, including ones that change (DHCP) and ones behind Docker's port mapping.
2. **Read the server's own interface addresses and accept those.** It is narrower, but it fails in the Docker image, where the container's addresses are not the ones the browser uses, and it goes stale when an address changes. Rejected.
3. **Only document `SOUS_MCP_ALLOWED_HOSTS`.** The user would have to list each LAN address, and again whenever DHCP changes it. The variable is also documented as an MCP setting, so nobody would look there for a browser bug. Rejected as the fix. The documentation still changes (see below).

## Behaviour

### Host

While `SOUS_MCP_ALLOWED_HOSTS` is unset, or lists no host (an empty value, as today), a write is allowed on `Host` when either holds:

- the host is one of the defaults, `localhost`, `127.0.0.1` and `::1`, by the rules in place today; or
- the host is an IP literal: an IPv4 address in dotted decimal (`192.168.1.20`), or an IPv6 address in brackets (`[fe80::1]`, `[::1]`). The port can be anything, as it can for a default.

When `SOUS_MCP_ALLOWED_HOSTS` lists at least one host, the list is the whole rule, as today. It replaces the defaults and turns the IP literal rule off: an IP literal is accepted only if it is listed. A user who sets the variable for a proxy name and also wants the LAN address adds that address to the list.

Nothing else changes in how `Host` is read. A missing or unreadable `Host`, and a host that is a name, are still checked against the list (or the defaults) only. A name that is not in it is refused, even when the `Origin` equals it.

What stays on the env var, as before:

- `localhost` stays in the defaults.
- `.local` mDNS names (`kitchen.local`) and every other name must be listed.
- A reverse proxy's public name (`sous.example.com`) must be listed.

### Origin

Unchanged: no `Origin` is allowed; an `Origin` equal to `http://{Host}` or `https://{Host}` is allowed; any other `Origin` must be listed in `SOUS_MCP_ALLOWED_ORIGINS`. `Origin: null` is refused unless listed.

### What a cross-site page can do

Take a page on another machine of the LAN, at `http://192.168.1.50:8000`, that tries to write to `http://192.168.1.20:3000`:

- Its `Origin` is `http://192.168.1.50:8000`. The target's `Host` is `192.168.1.20:3000`. They differ and the origin is not listed, so the route answers 403.
- Every write is a non-simple request. `PUT` and `DELETE` always are; `POST` and `PUT` carry `application/json`, which is not a CORS-safelisted type. The browser first sends an `OPTIONS` preflight. Sous never sends `Access-Control-Allow-*` headers, so the browser blocks the real request before it is sent.
- A page on the same IP at another port (`http://192.168.1.20:8080`) has a different `Origin` from the `Host` `192.168.1.20:3000`, so the same two points hold.
- A rebinding page has a hostname as its `Host`. The name is not in the list, so it is refused whatever its `Origin`.

The only page whose `Origin` equals the target's `Host` as an IP literal is a page Sous itself served from that address. A request with no `Origin` (curl, scripts) was allowed before and still is; a browser always adds `Origin` to these methods.

## Documentation

- [README](../../README.md): in the environment table, say that `SOUS_MCP_ALLOWED_HOSTS` and `SOUS_MCP_ALLOWED_ORIGINS` also apply to the browser's writes (the household page, members and meal reactions), and that while `SOUS_MCP_ALLOWED_HOSTS` is unset those writes also accept any IP literal `Host`. Say that setting it turns that off, and that names other than `localhost`, such as `.local` names and a reverse proxy's name, must be listed. Fix the reverse proxy paragraph: without the name, the MCP endpoint and the page's saves are refused; to keep the LAN address working too, list it beside the name.
- README, new section "Using Sous on your local network" next to the existing networking prose: the default `SOUS_ADDR` is `127.0.0.1:3000`, which other machines can't reach. Run with `SOUS_ADDR=0.0.0.0:3000` (the Docker image already listens there; publish the port with `-p 3000:3000`) and open `http://<machine's LAN address>:3000`. Say plainly that Sous has no login: anyone who can reach that address can read the plan and change the household page, the members and the reactions, so use it only on a network you trust. Point to the MCP guide's warning for `/mcp`. Update the sentence "keep Sous on the loopback address, or put an authenticated layer in front of it" so it no longer contradicts the new section.
- [MCP guide](../mcp.md): in the configuration table and the paragraph under it, say the two variables also gate the HTTP writes; that while `SOUS_MCP_ALLOWED_HOSTS` is unset those writes also accept an IP literal `Host`; and that `/mcp` itself does not. Keep the warning about exposing `/mcp`, and add that the writes are just as open to anyone who can reach the server.
- [Technical design](../technical-design.md): where the profile write says it "applies the same `Host` and `Origin` allowlists as `/mcp`", state the one difference: while `SOUS_MCP_ALLOWED_HOSTS` is unset, the HTTP writes also accept an IP literal `Host`. Keep it brief in the member and reaction paragraphs, which point back to it.
- Features [17](017-household-profile.md), [22](022-household-members.md) and [23](023-meal-reactions.md): leave them as written. They describe what shipped; this spec supersedes their `Host` rule.
- [Feature tracker](../README.md): add feature 28, depending on features 17, 22 and 23.
- No change to the OpenAPI document, if one lists the 403: the code and message stay.

## Acceptance criteria

1. **LAN IPv4:** with default settings, a `POST /api/members`, a `PUT /api/profile/{key}`, and a `PUT` and a `DELETE` on a reaction, each with `Host: 192.168.1.20:3000` and `Origin: http://192.168.1.20:3000`, succeed (201, 200, 200, 204).
2. **IPv6 literal:** the same with `Host: [fe80::1]:3000` and `Origin: http://[fe80::1]:3000` succeeds. So does `[::1]` with a port.
3. **No Origin:** an IP literal `Host` with no `Origin` succeeds.
4. **Names are still refused:** `Host: sous.example` with `Origin: http://sous.example` is 403 when `sous.example` is not listed, on all four routes, with default settings. So is `Host: kitchen.local:3000` with its own `Origin`.
5. **Listed names still work:** a name set in `SOUS_MCP_ALLOWED_HOSTS` works as before, with its own `Origin`. `localhost` works by default.
6. **Foreign `Origin` is refused:** with an IP literal `Host`, `Origin: http://192.168.1.50:8000` (another address), `http://192.168.1.20:8080` (same address, other port), `https://evil.example` and `null` are each 403, unless listed in `SOUS_MCP_ALLOWED_ORIGINS`. The 403 carries no `Access-Control-Allow-Origin`.
7. **Not an IP literal:** `Host` values that only look like one are refused as names when unlisted: `192.168.1.20.sous.example`, `999.1.1.1`, `1.2.3`, `0x7f.1`, an empty host and a missing `Host`.
8. **Setting the env var:** with `SOUS_MCP_ALLOWED_HOSTS=sous.example`, `sous.example` with its own `Origin` is accepted, while `localhost` and `192.168.1.20:3000` (each with its own `Origin`) are refused. With `SOUS_MCP_ALLOWED_HOSTS=sous.example,192.168.1.20`, `192.168.1.20:3000` is accepted. With an empty value (`SOUS_MCP_ALLOWED_HOSTS=`), the defaults and the IP literal rule apply, as when unset.
9. **Order unchanged:** the existing order of checks holds on every route; a refused `Host` or `Origin` is still the first answer.
10. **`/mcp` unchanged:** a request to `/mcp` with `Host: 192.168.1.20:3000` and default settings is still 403.
11. **End to end:** in a browser test against the test server, loading the household page and a day page by the machine's non-loopback address (or `Host` forced to one), saving a section, adding a member and rating a meal all succeed. If the test machine has no such address, criteria 1 to 3 cover it.
12. **Docs:** the README and the MCP guide say that the two variables apply to the browser's writes, what those writes accept while the host variable is unset, and that setting it turns the IP literal rule off. The README has the LAN section with `SOUS_ADDR=0.0.0.0:3000`, the Docker port, and the no-login warning.

## Verification

- Integration tests with a temporary SQLite database, as `tests/members.rs` and `tests/reactions.rs` do. Extend `host_and_origin_are_checked` in `tests/members.rs` and `host_and_origin_checks` in `tests/reactions.rs`. Add the profile write's equivalent in `tests/backend.rs` or beside the existing profile tests. Cover criteria 1 to 9 through `app_with_mcp` with its `McpConfig`, with raw requests that set `host` and `origin` by hand. Add the `/mcp` case (criterion 10) to `tests/mcp.rs`.
- Add a unit test for the IP literal check on its own: dotted IPv4, bracketed IPv6 with and without a port, and the near misses of criterion 7.
- Run `cargo test`. Before the change, the new LAN tests fail with 403; after it they pass, and the existing tests for names and origins pass unedited.
- Ask the user to load a page by the LAN address and try a save, a new member and a reaction. Do not start the server here.

## Decisions

- `/mcp` is not touched: no change to its check, and no rename or split of the `SOUS_MCP_*` variables.
- Setting `SOUS_MCP_ALLOWED_HOSTS` turns the IP literal rule off. The list is then the whole rule.
- The default `SOUS_ADDR` stays `127.0.0.1:3000`. The README explains how to listen on the LAN and that Sous has no login.
