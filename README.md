<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/logo-dark.svg">
    <img src="docs/assets/logo-light.svg" alt="Sous">
  </picture>
</h1>

Sous is a small, single-household web service that shows a weekly meal plan. It reads the plan from a SQLite
database and serves it as a mobile-friendly page: daily meals with nutrition summaries, shopping lists and prep
sessions. It also has a week archive by year, a JSON read API and an MCP endpoint for AI assistants.

The web pages and the API are read-only, with three exceptions. The household profile (preferences such as who
eats, diets and kitchen equipment) can be edited on the `/profile` page. Anyone who can reach the app can add to the
list of household members. And on a day page, each member can like or dislike a meal. A reaction belongs to that
one meal on that day, not to the recipe, and it does not change the profile. To add or change plans, connect an
assistant over [MCP](#mcp), or edit the database with another tool, such as `sqlite3` or a script. Changes show up on
the next page load. The app has no accounts or authentication.

Every page footer lets you say who you are by typing your name. As you type, it suggests the household members'
names: pick yours, or add a new one to introduce yourself. This is a convenience stored only in your browser, on that device. It is not an account system: nothing proves who you
are, the choice is sent only as the member in a reaction request, and it does not change what anyone can read or
write. The [OpenAPI document](docs/openapi.json) describes the member and reaction endpoints.

## Install

You need a Rust toolchain with edition 2024 support (Rust 1.85 or later) and `sqlite3` to load data. The frontend
is compiled during the Cargo build and embedded in the binary, so you don't need Node.

```sh
git clone <repository-url> sous
cd sous
cargo install --path .
```

This builds the `sous` binary and puts it on your `PATH`.

## Usage

Start the server:

```sh
sous            # or: make run
```

On startup Sous applies any pending migrations to the database, creating it if needed. Then it listens on
`http://127.0.0.1:3000`. To apply migrations without starting the server, run `sous migrate` (or `make migrate`).

Configure it with environment variables:

| Variable | Default | Purpose |
| --- | --- | --- |
| `SOUS_DATABASE` | `sous.db` | Path to the SQLite database |
| `SOUS_ADDR` | `127.0.0.1:3000` | Listen address |
| `APP_TIMEZONE` | `Europe/Berlin` | Timezone used to work out today and the current week |
| `SOUS_TRMNL_WEBHOOK_URL` | unset: off | Webhook URL of a TRMNL private plugin, see [TRMNL display](#trmnl-display) |
| `RUST_LOG` | unset: errors only (`make` sets `info`) | Log level, e.g. `info` or `sous=debug` |
| `SOUS_MCP_ALLOWED_HOSTS` | `localhost,127.0.0.1,::1` | Comma-separated `Host` values the MCP endpoint and the browser's writes accept |
| `SOUS_MCP_ALLOWED_ORIGINS` | unset: none | Comma-separated `Origin` values the MCP endpoint and the browser's writes accept; requests with any other `Origin` are rejected |

The two `SOUS_MCP_` variables also apply to the browser's writes: the household page, members and meal reactions.
While `SOUS_MCP_ALLOWED_HOSTS` is unset, those writes also accept any IP literal `Host`, such as `192.168.1.20:3000`.
Setting it turns that off. Names other than `localhost`, such as a `.local` name or a reverse proxy's name, must be
listed. `/mcp` itself does not take the IP literal rule: it accepts only the listed hosts, or the defaults.

### Pages and API

| Route | Shows |
| --- | --- |
| `/` | The current ISO week |
| `/<year>/<week>` | A specific ISO week, e.g. `/2026/44` |
| `/<date>` | One day of its week, e.g. `/2026-10-28` |
| `/<year>` | The stored weeks of one ISO week-year, newest first, e.g. `/2026` |
| `/api/<year>/<week>` | The full week as JSON |
| `/api/<date>` | The full week containing that date as JSON |
| `/api/<year>` | The year listing as JSON |

Weeks use ISO 8601 numbering (Monday to Sunday). A plan page shows one day at a time, with links to the previous
and next day, a Today link when you are on another date, and a month calendar that links every date and marks the days with shopping lists or prep sessions. The pages follow the [design system](docs/design-system.md), after Kandinsky's Bauhaus years. They have a light and a dark theme: pick Light, Dark or System at the foot of any page. System follows your device's color-scheme preference. The API is described in the [OpenAPI document](docs/openapi.json).

### MCP

Sous also serves a [Model Context Protocol](https://modelcontextprotocol.io) endpoint at
`http://127.0.0.1:3000/mcp`, so an assistant can plan weeks, recall earlier recipes and fetch today's shopping
lists. To connect Claude Code:

```sh
claude mcp add --transport http sous http://127.0.0.1:3000/mcp
```

Then ask it, for example, "What casserole did we have three weeks ago, and how do I make it?" or "What's on today's
shopping list?"

| Tool | Does |
| --- | --- |
| `get_context` | Today's date, the timezone, the current week and the household profile |
| `list_weeks` | Stored weeks in a date range |
| `get_week` | One complete week and its revision |
| `search_meals` | Meals whose name or description contains some text |
| `get_meal` | One meal with its recipe and date |
| `get_shopping_lists` | The shopping lists for one day, today by default |
| `save_week` | Creates or replaces one complete week |
| `update_profile_section` | Replaces the text of one household profile section |

`save_week` and `update_profile_section` are the tools that write. `save_week` replaces the whole week in one
transaction, and it fails with a conflict if the week changed since the assistant read it. `update_profile_section`
does the same for one profile section.

There is no authentication: keep Sous on the loopback address or on a network you trust (see
[Using Sous on your local network](#using-sous-on-your-local-network)), or put an authenticated layer in front of it.
The [MCP guide](docs/mcp.md) covers every tool, the save semantics and worked examples.

### TRMNL display

Sous can send today's menu to a [TRMNL](https://trmnl.com) ePaper display. Set `SOUS_TRMNL_WEBHOOK_URL` to the webhook
URL of a TRMNL private plugin. Sous then sends the menu at startup, after a save that changes it and when the date
changes. The URL is a secret and Sous never logs it. Without the variable, Sous makes no outbound connection. The
[TRMNL guide](docs/trmnl.md) covers the setup and the templates.

### Using Sous on your local network

By default `SOUS_ADDR` is `127.0.0.1:3000`, which other machines can't reach. To use Sous from a phone or another
computer, listen on every interface:

```sh
SOUS_ADDR=0.0.0.0:3000 make run
```

The Docker image already listens on `0.0.0.0:3000`; publish the port with `-p 3000:3000`. Then open
`http://<the machine's LAN address>:3000`, for example `http://192.168.1.20:3000`. The pages and their saves work with
the IP address as is. A `.local` name or any other name must be added to `SOUS_MCP_ALLOWED_HOSTS` first.

Sous has no login. Anyone who can reach that address can read the plan and change the household page, the members and
the reactions. Use it only on a network you trust. For `/mcp`, read the warning in the
[MCP guide](docs/mcp.md#configuration).

### Adding data

The schema is defined in the [migrations](migrations) and documented in the
[technical design](docs/technical-design.md). The [fixtures](fixtures) hold a complete example week plus two
earlier weeks for trying recipe recall. To load them into a fresh database:

```sh
make reset      # deletes sous.db, migrates, and loads the fixtures
make run
```

Then open <http://127.0.0.1:3000/2026/44>.

## Docker

The image runs Sous from `scratch`: one statically linked binary, an empty `/data` for the database and an empty
`/tmp`. Build it from a checkout and run it with a named volume:

```sh
docker build -t sous .
docker run -d --name sous -p 3000:3000 -v sous-data:/data sous
```

Then open <http://localhost:3000>. Sous creates `/data/sous.db` on first start and keeps it in the volume. The
process runs as UID 65532, and a new named volume takes the ownership of `/data`. `docker stop sous` shuts the server
down gracefully. To apply migrations without starting the server:

```sh
docker run --rm -v sous-data:/data sous migrate
```

The image sets these defaults. Override any of them with `-e`; `APP_TIMEZONE`, `SOUS_TRMNL_WEBHOOK_URL` and the MCP
variables keep the defaults from the table above.

| Variable | Image default |
| --- | --- |
| `SOUS_ADDR` | `0.0.0.0:3000` |
| `SOUS_DATABASE` | `/data/sous.db` |
| `RUST_LOG` | `info` |

Tagged releases are published for linux/amd64 and linux/arm64 to the GitHub Container Registry as
`ghcr.io/<owner>/<repo>`, where `<owner>/<repo>` is the lowercase name of the GitHub repository. Version `X.Y.Z` is
available as `X.Y.Z`, `X.Y` and `latest`. Pre-releases get only their own version tag. Use the same `docker run`
command with that name in place of `sous`.

A bind mount replaces the volume's ownership handling, so the host directory must be writable by UID 65532, or you
must run the container with a matching `--user`, for example `--user "$(id -u):$(id -g)"`.

Behind a reverse proxy, set `SOUS_MCP_ALLOWED_HOSTS` to the public host name, for example
`-e SOUS_MCP_ALLOWED_HOSTS=sous.example.com`. Without the name, the MCP endpoint and the page's saves are refused. To
keep the LAN address working too, list it beside the name, for example
`-e SOUS_MCP_ALLOWED_HOSTS=sous.example.com,192.168.1.20`. As elsewhere, Sous has no authentication.

The image has no shell or `sqlite3`, so seed the database from the host. Create it in a directory on the host, stop
any server using it, and mount that directory:

```sh
mkdir data
SOUS_DATABASE=data/sous.db make reset
docker run -d -p 3000:3000 --user "$(id -u):$(id -g)" -v "$PWD/data:/data" sous
```

There is no `HEALTHCHECK`, because the image has no shell or probe tool. Orchestrators should probe `GET /`.

## Development

```sh
make test           # cargo test
make test-browser   # browser tests; need Chrome or Chromium
```

GitHub Actions runs the format check, clippy, the tests and the browser tests on every pull request and every push
to `main`.

The browser tests find Chrome on your `PATH` or in its standard install location. To use a different browser
binary, set `CHROME` to its path.

See the [feature tracker](docs/README.md) for specs.
