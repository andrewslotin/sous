const { useState, useEffect, useRef } = React;

const THEME_KEY = "sous-theme";
const DARK_QUERY = "(prefers-color-scheme: dark)";

// The stored choice: "light", "dark" or "system" (nothing stored, an unknown value or unreadable storage).
function storedTheme() {
  try {
    const value = window.localStorage.getItem(THEME_KEY);
    return value === "light" || value === "dark" ? value : "system";
  } catch (e) {
    return "system";
  }
}

const TICKS_KEY = "sous-shopping-ticks";
const TICK_DAYS = 30;

function validTick(entry) {
  return (
    typeof entry === "object" &&
    entry !== null &&
    !Array.isArray(entry) &&
    typeof entry.text === "string" &&
    typeof entry.at === "string" &&
    /^\d{4}-\d{2}-\d{2}$/.test(entry.at) &&
    isoDate(dayNumber(entry.at)) === entry.at
  );
}

// Writes the ticks; unavailable or full storage is ignored, the ticks then last while the page is open.
function saveTicks(ticks) {
  try {
    window.localStorage.setItem(TICKS_KEY, JSON.stringify(ticks));
  } catch (e) {
    // Nothing to show: the page keeps working without storage.
  }
}

// The stored ticks that are well formed and at most TICK_DAYS old; expired entries are removed from storage.
function loadTicks(today) {
  const kept = {};
  let expired = false;
  try {
    const stored = JSON.parse(window.localStorage.getItem(TICKS_KEY));
    if (typeof stored === "object" && stored !== null && !Array.isArray(stored)) {
      const oldest = dayNumber(today) - TICK_DAYS;
      for (const id of Object.keys(stored)) {
        if (!validTick(stored[id])) continue;
        if (dayNumber(stored[id].at) < oldest) expired = true;
        else kept[id] = stored[id];
      }
    }
  } catch (e) {
    return kept;
  }
  if (expired) saveTicks(kept);
  return kept;
}

// A tick counts only while the item's text is the one that was ticked.
function isTicked(ticks, item) {
  return Object.prototype.hasOwnProperty.call(ticks, item.id) && ticks[item.id].text === item.text;
}

// Sets data-theme to the theme in effect; "system" resolves through the device's preference.
function applyTheme(choice) {
  const theme = choice === "system" ? (window.matchMedia(DARK_QUERY).matches ? "dark" : "light") : choice;
  document.documentElement.setAttribute("data-theme", theme);
}

const THEME_OPTIONS = [
  ["light", "Light"],
  ["dark", "Dark"],
  ["system", "System"],
];

const KEEP_AWAKE_KEY = "sous-keep-awake";
const COARSE_QUERY = "(pointer: coarse)";
const LANDSCAPE_QUERY = "(orientation: landscape)";

function currentOrientation() {
  return window.matchMedia(LANDSCAPE_QUERY).matches ? "landscape" : "portrait";
}

// The stored tap, { on, orientation }, or null (nothing stored, a malformed value or unreadable storage).
function storedKeepAwake() {
  try {
    const value = JSON.parse(window.localStorage.getItem(KEEP_AWAKE_KEY));
    if (
      typeof value === "object" &&
      value !== null &&
      !Array.isArray(value) &&
      typeof value.on === "boolean" &&
      (value.orientation === "portrait" || value.orientation === "landscape")
    ) {
      return value;
    }
  } catch (e) {
    // Unreadable storage counts as nothing stored.
  }
  return null;
}

// Holds the screen wake lock while it is wanted: the choice is On and the page is visible.
// At most one request is in flight, and a sentinel that arrives after the choice became Off is released.
function createWakeLock() {
  let on = false;
  let sentinel = null;
  let pending = false;
  const sync = () => {
    if (!on) {
      if (sentinel !== null) {
        const s = sentinel;
        sentinel = null;
        s.release().catch(() => {});
      }
      return;
    }
    if (document.visibilityState !== "visible" || sentinel !== null || pending) return;
    pending = true;
    navigator.wakeLock.request("screen").then(
      (s) => {
        pending = false;
        if (!on) {
          s.release().catch(() => {});
          return;
        }
        sentinel = s;
        s.addEventListener("release", () => {
          if (sentinel === s) sentinel = null;
        });
      },
      // Refused: stay On and show nothing; the next visibility change or click asks again.
      () => {
        pending = false;
      },
    );
  };
  return {
    setOn(next) {
      on = next;
      sync();
    },
    sync,
  };
}

// The Keep awake group. On a touch device (coarse pointer) orientation sets the choice: landscape On, portrait Off,
// and a tap holds until the next rotation. On a desktop the choice is the stored one.
function KeepAwake() {
  const [touch] = useState(() => window.matchMedia(COARSE_QUERY).matches);
  const [on, setOn] = useState(() => {
    const stored = storedKeepAwake();
    if (!touch) return stored ? stored.on : false;
    const orientation = currentOrientation();
    return stored && stored.orientation === orientation ? stored.on : orientation === "landscape";
  });
  const lock = useRef(null);
  if (lock.current === null) lock.current = createWakeLock();
  useEffect(() => lock.current.setOn(on), [on]);
  // A hidden page loses its lock; ask again when it is visible, and on a click if a request was refused.
  useEffect(() => {
    const sync = () => lock.current.sync();
    document.addEventListener("visibilitychange", sync);
    document.addEventListener("click", sync);
    return () => {
      document.removeEventListener("visibilitychange", sync);
      document.removeEventListener("click", sync);
    };
  }, []);
  // A rotation ends a tap's override.
  useEffect(() => {
    if (!touch) return undefined;
    const query = window.matchMedia(LANDSCAPE_QUERY);
    const onChange = () => {
      setOn(query.matches);
      try {
        window.localStorage.removeItem(KEEP_AWAKE_KEY);
      } catch (e) {
        // Storage is unavailable: the choice still applies to the open page.
      }
    };
    query.addEventListener("change", onChange);
    return () => query.removeEventListener("change", onChange);
  }, [touch]);
  const choose = (next) => {
    setOn(next);
    try {
      window.localStorage.setItem(KEEP_AWAKE_KEY, JSON.stringify({ on: next, orientation: currentOrientation() }));
    } catch (e) {
      // Storage is unavailable: the choice still applies to the open page.
    }
  };
  return (
    <div className="choice keep-awake" role="radiogroup" aria-labelledby="keep-awake-label">
      <span id="keep-awake-label" className="choice-label keep-awake-label">
        Keep awake
      </span>
      {[
        ["off", "Off"],
        ["on", "On"],
      ].map(([value, label]) => (
        <label key={value} className="choice-option keep-awake-option">
          <input
            type="radio"
            name="keep-awake"
            value={value}
            checked={on === (value === "on")}
            onChange={() => choose(value === "on")}
          />
          <span>{label}</span>
        </label>
      ))}
    </div>
  );
}

const MEMBER_KEY = "sous-member";

// The stored member id, or null (nothing stored or unreadable storage).
function storedMember() {
  try {
    return window.localStorage.getItem(MEMBER_KEY);
  } catch (e) {
    return null;
  }
}

// Saves or clears the chosen member id; unavailable storage is ignored, the choice then lasts while the page is open.
function saveMember(id) {
  try {
    if (id === null) window.localStorage.removeItem(MEMBER_KEY);
    else window.localStorage.setItem(MEMBER_KEY, id);
  } catch (e) {
    // Nothing to show: the page keeps working without storage.
  }
}

// Shared by the footer selector and the day page's reactions: the chosen id and the last loaded list (null until loaded).
// `kept` holds the latest icon chosen per meal (meal id to value) while no member is chosen; page memory only.
// `busy` is true while the selector has a request in flight (an add or a reload).
const memberStore = { state: { members: null, selectedId: storedMember() }, listeners: new Set(), kept: new Map(), busy: false };

// A page restored from the back/forward cache keeps its memory: leaving the page forgets the kept choices.
window.addEventListener("pagehide", () => memberStore.kept.clear());

function setMemberState(patch) {
  memberStore.state = { ...memberStore.state, ...patch };
  memberStore.listeners.forEach((listener) => listener());
}

function subscribeMembers(listener) {
  memberStore.listeners.add(listener);
  return () => memberStore.listeners.delete(listener);
}

function memberSnapshot() {
  return memberStore.state;
}

// Scrolls the footer's member selector to the middle of the page: smoothly, or at once for reduced motion.
function scrollToMemberSelector(section) {
  const reduce = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  section.scrollIntoView({ behavior: reduce ? "auto" : "smooth", block: "center" });
}

// Focuses a selector control for a reaction prompt and shows the prompt message. The control keeps the focus
// outline (`data-prompted`) until it blurs, even after a pointer click. `preventScroll` leaves the smooth scroll alone.
function focusPrompted(target) {
  target.setAttribute("data-prompted", "");
  target.addEventListener("blur", () => target.removeAttribute("data-prompted"), { once: true });
  target.focus({ preventScroll: true });
  if (document.activeElement !== target) target.removeAttribute("data-prompted");
  else if (memberStore.prompt) memberStore.prompt();
}

// The control a reaction prompt focuses as it is: the name field when the form is open, else "Try again" after a load error.
// With neither, "Introduce yourself" is not focused: the prompt opens the form instead (see `runMemberPrompt`).
// A control is ready only when it exists, is enabled and no request is in flight.
function memberPromptTarget(section) {
  return section.querySelector("#member-name") || section.querySelector(".member-retry");
}

function memberPromptReady(target) {
  return target !== null && !target.disabled && !memberStore.busy;
}

// Whether the selector can take a reaction prompt now: it has a target, or a link that opens the form.
function memberPromptAvailable(section) {
  return memberPromptReady(memberPromptTarget(section) || section.querySelector(".member-introduce"));
}

// Carries out a reaction prompt: focuses the open field or "Try again", or opens the form (which then focuses its field).
function runMemberPrompt(section) {
  const target = memberPromptTarget(section);
  if (target !== null) focusPrompted(target);
  else if (memberStore.openForm) memberStore.openForm();
}

// At most this many suggestions show.
const MEMBER_SUGGESTION_LIMIT = 6;

// The members whose names contain the draft (ignoring case): names that start with it first, then the others,
// each in household order.
function memberSuggestions(members, draft) {
  const q = draft.trim().toLowerCase();
  if (q === "") return [];
  const matches = members.filter((m) => m.displayName.toLowerCase().includes(q));
  const starts = matches.filter((m) => m.displayName.toLowerCase().startsWith(q));
  return [...starts, ...matches.filter((m) => !starts.includes(m))].slice(0, MEMBER_SUGGESTION_LIMIT);
}

// A suggestion's name with the first match in a <mark>. A name whose length changes when lower-cased ("İ") has no mark,
// since the match's position in the lower-cased text is not its position in the name.
function markedName(displayName, draft) {
  const q = draft.trim().toLowerCase();
  const lower = displayName.toLowerCase();
  if (lower.length !== displayName.length) return displayName;
  const i = lower.indexOf(q);
  return (
    <>
      {displayName.slice(0, i)}
      <mark>{displayName.slice(i, i + q.length)}</mark>
      {displayName.slice(i + q.length)}
    </>
  );
}

function useMemberState() {
  return React.useSyncExternalStore(subscribeMembers, memberSnapshot);
}

// The list with `member` added, unless it is already there.
function withMember(list, member) {
  return list.some((m) => m.id === member.id) ? list : [...list, member];
}

// Who is using Sous on this device: "Introduce yourself", or "Hi, Ana! Not you?". Either link opens a name field that
// suggests the household's matching names; choosing one, or adding a name the server already knows, picks that member.
// The choice is a local convenience (only the id is stored); it is sent only as the member id of a reaction write.
function MemberSelector() {
  const { members, selectedId } = useMemberState();
  const [formOpen, setFormOpen] = useState(false);
  const [name, setName] = useState("");
  const [busy, setBusy] = useState(false);
  // Whether the suggestion list is open (only typing opens it), and the index of the active row, or null.
  const [open, setOpen] = useState(false);
  const [active, setActive] = useState(null);
  // One message at a time: { kind: "using" | "failed" | "load" | "prompt", member? }, or null.
  const [status, setStatus] = useState(null);
  const root = useRef(null);
  const focusNext = useRef(null);
  const alive = useRef(true);
  const selectedRef = useRef(selectedId);
  const inFlight = useRef(false);
  const listRequest = useRef(0);
  const promptFocus = useRef(false);
  const setFlight = (value) => {
    inFlight.current = value;
    memberStore.busy = value;
  };

  // Move focus after the render that creates its target.
  useEffect(() => {
    if (focusNext.current === null) return;
    const target = root.current.querySelector(focusNext.current);
    // A target not yet rendered, or still disabled (a request is finishing), is tried again on the next render.
    if (!target || target.disabled) return;
    focusNext.current = null;
    // A reaction prompt opened the form: its field takes the prompted focus, outline and message.
    if (promptFocus.current) {
      promptFocus.current = false;
      focusPrompted(target);
    } else target.focus();
  });

  // A reaction prompt activated before the list arrived: focus the selector once it has a target,
  // unless the user has since moved focus elsewhere.
  useEffect(() => {
    const prompt = memberStore.focusPending;
    if (!prompt) return;
    // A member got chosen meanwhile (the add succeeded): the prompt is moot.
    if (members !== null && members.some((m) => m.id === selectedId)) {
      memberStore.focusPending = null;
      return;
    }
    // Still loading, or a request is in flight: wait for a later render.
    if (!memberPromptAvailable(root.current)) return;
    memberStore.focusPending = null;
    if (prompt.isConnected && (document.activeElement === prompt || document.activeElement === document.body)) {
      scrollToMemberSelector(root.current);
      runMemberPrompt(root.current);
    }
  });

  // Fetches the household's list in its order, and stores it, dropping a saved id the list lacks.
  // Does nothing when the page is gone or a newer request has been made; rejects when the response is not a valid list.
  // `stored` runs right after the list is stored, in the same step, so a message it clears cannot overwrite one the new
  // render asks for.
  const fetchList = (stored) => {
    const request = ++listRequest.current;
    return fetch("/api/members")
      .then((res) => (res.status === 200 ? res.json() : Promise.reject(new Error("status"))))
      .then((body) => {
        if (!alive.current || request !== listRequest.current) return;
        if (!body || !Array.isArray(body.members)) throw new Error("shape");
        const patch = { members: body.members };
        if (selectedRef.current !== null && !body.members.some((m) => m.id === selectedRef.current)) {
          selectedRef.current = null;
          saveMember(null);
          patch.selectedId = null;
        }
        setMemberState(patch);
        if (stored) stored();
      });
  };

  const load = () => {
    return fetchList(() => setStatus(null))
      .catch(() => {
        if (alive.current) setStatus({ kind: "load" });
      });
  };

  // After an add, a quiet reload puts the list back in household order. It leaves the message alone, a failure keeps the
  // list as it is, and the caller waits for it so the add stays in flight until the list is back in order.
  const refresh = () => fetchList().catch(() => {});

  useEffect(() => {
    alive.current = true;
    // A reaction icon asks for the prompt message; a load error stays, since "Try again" is then the focus target.
    memberStore.prompt = () => setStatus((s) => (s !== null && s.kind === "load" ? s : { kind: "prompt" }));
    // A reaction icon with no one chosen opens the form like "Introduce yourself"; its field then takes the focus.
    memberStore.openForm = () => {
      promptFocus.current = true;
      openForm();
    };
    load();
    return () => {
      alive.current = false;
      memberStore.prompt = null;
      memberStore.openForm = null;
      memberStore.busy = false;
    };
  }, []);

  const select = (member) => {
    selectedRef.current = member.id;
    saveMember(member.id);
    setMemberState({ selectedId: member.id });
    setFormOpen(false);
    setName("");
    setOpen(false);
    setActive(null);
    setStatus({ kind: "using", member });
    focusNext.current = ".member-change";
  };

  const retry = () => {
    setFlight(true);
    setBusy(true);
    load().then(() => {
      setFlight(false);
      if (alive.current) setBusy(false);
    });
  };

  // "Introduce yourself" and "Not you?" open the form with an empty field; whoever is chosen stays chosen.
  const openForm = () => {
    setFormOpen(true);
    setName("");
    setOpen(false);
    setActive(null);
    setStatus(null);
    focusNext.current = "#member-name";
  };

  // Closes the form: clears the field and any message, and puts focus back on the link that opened it.
  const cancel = () => {
    if (inFlight.current) return;
    const { members: list, selectedId: id } = memberStore.state;
    const chosen = list !== null && list.some((m) => m.id === id);
    setFormOpen(false);
    setName("");
    setOpen(false);
    setActive(null);
    setStatus(null);
    focusNext.current = chosen ? ".member-change" : ".member-introduce";
  };

  const submit = (event) => {
    event.preventDefault();
    if (inFlight.current) return;
    setFlight(true);
    setBusy(true);
    setOpen(false);
    setActive(null);
    fetch("/api/members", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ displayName: name }),
    })
      .then((res) => res.json().then((body) => [res.status, body]))
      .then(([code, body]) => {
        if (!alive.current) return;
        if (code === 201 && body && typeof body.id === "string" && typeof body.displayName === "string") {
          const member = { id: body.id, displayName: body.displayName };
          setMemberState({ members: withMember(memberStore.state.members, member) });
          select(member);
          return refresh();
        } else if (
          code === 409 &&
          body &&
          body.member &&
          typeof body.member.id === "string" &&
          typeof body.member.displayName === "string"
        ) {
          // The name is taken: choose the member who has it, even one this page's list hasn't seen.
          const member = { id: body.member.id, displayName: body.member.displayName };
          setMemberState({ members: withMember(memberStore.state.members, member) });
          select(member);
          return refresh();
        } else {
          setStatus({ kind: "failed" });
        }
      })
      .catch(() => {
        if (alive.current) setStatus({ kind: "failed" });
      })
      .then(() => {
        setFlight(false);
        if (alive.current) setBusy(false);
      });
  };

  const current = members === null ? null : members.find((m) => m.id === selectedId) || null;
  const rows = members === null ? [] : memberSuggestions(members, name);
  const listShown = formOpen && open && !busy && rows.length > 0;
  const onKeyDown = (event) => {
    if (event.key === "ArrowUp" && listShown) {
      event.preventDefault();
      setActive(active === null ? 0 : (active + 1) % rows.length);
    } else if (event.key === "ArrowDown" && listShown) {
      event.preventDefault();
      setActive(active === null || active === 0 ? rows.length - 1 : active - 1);
    } else if (event.key === "Enter" && listShown && active !== null) {
      event.preventDefault();
      select(rows[active]);
    } else if (event.key === "Escape") {
      if (listShown) {
        event.preventDefault();
        setOpen(false);
        setActive(null);
      } else if (!inFlight.current) {
        cancel();
      }
    }
  };
  let message = null;
  if (status !== null) {
    if (status.kind === "using") message = <p className="visually-hidden">Hi, {status.member.displayName}!</p>;
    else if (status.kind === "prompt") message = <p className="member-message">Choose who you are to rate meals.</p>;
    else if (status.kind === "failed") message = <p className="member-message">Couldn't add your name. Try again.</p>;
    else {
      message = (
        <p className="member-message">
          Couldn't load household members.{" "}
          <button type="button" className="member-link member-retry" disabled={busy} onClick={retry}>
            Try again
          </button>
        </p>
      );
    }
  }
  let body = null;
  if (members !== null && formOpen) {
    body = (
      <form className="member-form" noValidate onSubmit={submit}>
        <label className="choice-label member-field-label" htmlFor="member-name">
          Your name
        </label>
        <div className="member-combo">
          <input
            id="member-name"
            className="member-input"
            type="text"
            autoComplete="off"
            required
            role="combobox"
            aria-autocomplete="list"
            aria-expanded={listShown ? "true" : "false"}
            aria-controls="member-suggestions"
            aria-activedescendant={listShown && active !== null ? "member-option-" + rows[active].id : undefined}
            value={name}
            onChange={(event) => {
              setName(event.target.value);
              setActive(null);
              setOpen(!inFlight.current);
            }}
            onBlur={() => {
              setOpen(false);
              setActive(null);
            }}
            onKeyDown={onKeyDown}
          />
          {listShown && (
            <ul id="member-suggestions" className="member-suggestions" role="listbox" aria-label="Household members">
              {rows.map((m, i) => (
                <li
                  key={m.id}
                  id={"member-option-" + m.id}
                  className="member-option"
                  role="option"
                  aria-selected={i === active ? "true" : "false"}
                  onMouseDown={(event) => event.preventDefault()}
                  onClick={() => select(m)}
                >
                  {markedName(m.displayName, name)}
                </li>
              ))}
            </ul>
          )}
        </div>
        <button type="submit" className="member-link member-add" disabled={busy}>
          Add
        </button>
        <button type="button" className="member-link member-cancel" disabled={busy} onClick={cancel}>
          Cancel
        </button>
      </form>
    );
  } else if (members !== null && current !== null) {
    body = (
      <p className="member-greeting">
        Hi, <span className="member-name">{current.displayName}</span>!{" "}
        <button type="button" className="member-link member-change" disabled={busy} onClick={openForm}>
          Not you?
        </button>
      </p>
    );
  } else if (members !== null) {
    body = (
      <button type="button" className="member-link member-introduce" disabled={busy} onClick={openForm}>
        Introduce yourself
      </button>
    );
  }
  const shown = status !== null && status.kind !== "using";
  return (
    <section className="member" aria-label="Household member" ref={root}>
      {body}
      <div role="status" className={shown ? "member-status is-shown" : "member-status"}>
        {message}
      </div>
    </section>
  );
}

// The footer: a link to the household profile (every page but the profile's own), the member selector, then the theme toggle.
// `from` is the page path the link carries, so the household page can link back to it.
// Day pages pass `keepAwake`: the Keep awake group follows Theme, where the browser can hold a wake lock.
function ThemeToggle({ profileLink = true, from = null, keepAwake = false }) {
  const showKeepAwake = keepAwake && "wakeLock" in navigator;
  const [choice, setChoice] = useState(storedTheme);
  // While the choice is System, follow the device's preference as it changes.
  useEffect(() => {
    if (choice !== "system") return undefined;
    const query = window.matchMedia(DARK_QUERY);
    const onChange = () => applyTheme("system");
    query.addEventListener("change", onChange);
    return () => query.removeEventListener("change", onChange);
  }, [choice]);
  const choose = (next) => {
    try {
      if (next === "system") window.localStorage.removeItem(THEME_KEY);
      else window.localStorage.setItem(THEME_KEY, next);
    } catch (e) {
      // Storage is unavailable: the choice still applies to the open page.
    }
    setChoice(next);
    applyTheme(next);
  };
  const theme = (
    <div className="choice theme" role="radiogroup" aria-labelledby="theme-label">
      <span id="theme-label" className="choice-label theme-label">
        Theme
      </span>
      {THEME_OPTIONS.map(([value, label]) => (
        <label key={value} className="choice-option theme-option">
          <input type="radio" name="theme" value={value} checked={choice === value} onChange={() => choose(value)} />
          <span>{label}</span>
        </label>
      ))}
    </div>
  );
  return (
    <footer className="footer">
      {profileLink && (
        <a className="footer-link" href={from === null ? "/profile" : "/profile?from=" + from}>
          Household
        </a>
      )}
      <MemberSelector />
      {showKeepAwake ? (
        <div className="footer-row">
          {theme}
          <span className="footer-dot" aria-hidden="true">
            ·
          </span>
          <KeepAwake />
        </div>
      ) : (
        theme
      )}
    </footer>
  );
}

// Circle = Sous, square = shopping, triangle = prep. Decorative: the label beside it carries the meaning.
function Shape({ kind }) {
  return <span className={`shape shape-${kind}`} aria-hidden="true"></span>;
}

const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
const WEEKDAY_NAMES = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];

const MEAL_KINDS = ["Breakfast", "Lunch", "Dinner", "Snack"];

// Display a number with at most one decimal place, dropping a trailing ".0".
function fmt(n) {
  return String(Math.round(n * 10) / 10);
}

// "2026-10-26" -> "Oct 26" (parsed manually; no Date, so no timezone shifts).
function formatDay(iso) {
  const [, month, day] = iso.split("-").map(Number);
  return `${MONTHS[month - 1]} ${day}`;
}

function formatDateRange(week) {
  return `${formatDay(week.startDate)} – ${formatDay(week.endDate)}`;
}

// "2026-10-26" -> "Oct 26, 2026".
function formatDayWithYear(iso) {
  return `${formatDay(iso)}, ${Number(iso.split("-")[0])}`;
}

// "Oct 26 – Nov 1, 2026" within one year, "Dec 28, 2026 – Jan 3, 2027" across years.
function formatRangeWithYear(start, end) {
  const startYear = start.split("-")[0];
  const endYear = end.split("-")[0];
  if (startYear === endYear) {
    return `${formatDay(start)} – ${formatDayWithYear(end)}`;
  }
  return `${formatDayWithYear(start)} – ${formatDayWithYear(end)}`;
}

function DaySummary({ meals }) {
  const sum = (key) => meals.reduce((acc, m) => acc + m[key], 0);
  const items = [
    { label: "Calories", value: sum("kcal"), unit: "kcal", cls: "c-kcal" },
    { label: "Protein", value: sum("proteinG"), unit: "g", cls: "c-protein" },
    { label: "Fat", value: sum("fatG"), unit: "g", cls: "c-fat" },
    { label: "Carbs", value: sum("carbsG"), unit: "g", cls: "c-carbs" },
    { label: "Fiber", value: sum("fiberG"), unit: "g", cls: "c-fiber" },
  ];
  return (
    <div className="summary">
      {items.map((item) => (
        <div key={item.label} className="summary-item">
          <div className={`summary-value ${item.cls}`}>
            {fmt(item.value)}
            <span className="summary-unit">{item.unit}</span>
          </div>
          <div className="summary-label">{item.label}</div>
        </div>
      ))}
    </div>
  );
}

// Brings the footer's member selector to the name field: focuses the field if the form is open, else opens the form and
// focuses its field, else (after a load error) focuses Try again. While none of that is possible yet (loading, or a request
// in flight), the selector is scrolled into view and the request waits.
function focusMemberSelector(event) {
  const section = document.querySelector("section.member");
  if (section === null) return;
  scrollToMemberSelector(section);
  if (memberPromptAvailable(section)) runMemberPrompt(section);
  else memberStore.focusPending = event.currentTarget;
}

const REACTION_VALUES = ["like", "dislike"];

// The design system's icon drawings: a heart and a thumbs down, 24px viewBox, drawn as outlines.
const REACTION_ICONS = {
  like: ["M12 20.3l-1.1-1C6.4 15.2 3.5 12.6 3.5 9.4 3.5 6.8 5.5 4.8 8.1 4.8c1.5 0 2.9.7 3.9 1.8 1-1.1 2.4-1.8 3.9-1.8 2.6 0 4.6 2 4.6 4.6 0 3.2-2.9 5.8-7.4 9.9z"],
  dislike: [
    "M17 3.5v10l-3.8 6.9a1.6 1.6 0 0 1-1.5.9 2 2 0 0 1-1.9-2.5l.9-3.8H5.4a1.9 1.9 0 0 1-1.9-2.2l1.2-7.2a2.4 2.4 0 0 1 2.4-2.1z",
    "M17 3.5h3.5v10H17z",
  ],
};

// "Ana", "Ana and Ben", "Ana, Ben and Chiara".
function andList(names) {
  return names.length < 2 ? names.join("") : names.slice(0, -1).join(", ") + " and " + names[names.length - 1];
}

// "Liked by Ana and Ben. Disliked by Chiara." from the known members (in selector order) and one meal's reactions.
function reactionSummary(members, rows) {
  const side = (value, label) => {
    const names = members
      .filter((m) => rows.some((r) => r.memberId === m.id && r.value === value))
      .map((m) => m.displayName);
    return names.length > 0 ? `${label} ${andList(names)}.` : "";
  };
  return [side("like", "Liked by"), side("dislike", "Disliked by")].filter((s) => s !== "").join(" ");
}

function MealCard({ meal, members, selectedId, rows, onReaction }) {
  const [expanded, setExpanded] = useState(false);
  // Always mounted, unlike the details: writes in flight and the failure notice survive a collapse.
  const [pending, setPending] = useState([]);
  const [failed, setFailed] = useState(false);
  const root = useRef(null);
  const refocus = useRef(null);
  const selected = members.find((m) => m.id === selectedId) || null;
  const valueOf = (memberId) => {
    const row = rows.find((r) => r.memberId === memberId);
    return row ? row.value : null;
  };

  // A disabled button drops focus; give it back once its write is over.
  useEffect(() => {
    if (refocus.current === null || pending.includes(refocus.current.memberId)) return;
    const { cls } = refocus.current;
    refocus.current = null;
    const target = root.current.querySelector("." + cls);
    if (target && !target.disabled) target.focus();
  });

  // A choice made before any member was chosen is saved once one is: it sets, and sends nothing if already saved.
  useEffect(() => {
    if (selected === null || !memberStore.kept.has(meal.id)) return;
    const value = memberStore.kept.get(meal.id);
    memberStore.kept.delete(meal.id);
    if (valueOf(selected.id) !== value) write(selected.id, value, false);
  }, [selected === null ? null : selected.id]);

  // Set `value` for the selected member, or clear it when it is already their confirmed reaction.
  const choose = (value, event) => {
    const memberId = selected.id;
    if (pending.includes(memberId)) return;
    const clearing = valueOf(memberId) === value;
    if (document.activeElement === event.currentTarget) refocus.current = { memberId, cls: "reaction-" + value };
    write(memberId, value, clearing);
  };

  // Sends the write (a clear when `clearing`) and applies the answer through `onReaction`.
  const write = (memberId, value, clearing) => {
    setFailed(false);
    setPending((list) => [...list, memberId]);
    const url = `/api/meals/${meal.id}/reactions/${memberId}`;
    const request = clearing
      ? fetch(url, { method: "DELETE" })
      : fetch(url, {
          method: "PUT",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ value }),
        });
    request
      .then((res) => {
        if (clearing) {
          if (res.status !== 204) throw new Error("status");
          return null;
        }
        if (res.status !== 200) throw new Error("status");
        return res.json().then((body) => {
          if (!body || !REACTION_VALUES.includes(body.value)) throw new Error("shape");
          return body.value;
        });
      })
      .then((stored) => onReaction(meal.id, memberId, stored))
      .catch(() => setFailed(true))
      .then(() => setPending((list) => list.filter((id) => id !== memberId)));
  };

  const kind = MEAL_KINDS.includes(meal.type) ? meal.type.toLowerCase() : "snack";
  const detailsId = `meal-${meal.id}`;
  const metaId = `${detailsId}-meta`;
  const kcalId = `${detailsId}-kcal`;
  const busy = selected ? pending.includes(selected.id) : false;
  const sentence = members.length > 0 ? reactionSummary(members, rows) : "";
  const macros = [
    { label: "P", value: meal.proteinG, cls: "c-protein" },
    { label: "F", value: meal.fatG, cls: "c-fat" },
    { label: "C", value: meal.carbsG, cls: "c-carbs" },
    { label: "Fib", value: meal.fiberG, cls: "c-fiber" },
  ];
  return (
    <div className={`meal meal-${kind}${expanded ? " is-open" : ""}`} ref={root}>
      <div className="meal-head">
        <span className="meal-meta" id={metaId}>
          <span className="meal-indicator" aria-hidden="true">
            {expanded ? "−" : "+"}
          </span>
          <span className="meal-type">{meal.type}</span>
          {meal.forTwo && <span className="badge badge-two">For two</span>}
          {meal.assemblyTime && <span className="badge badge-assembly">Assemble {meal.assemblyTime}</span>}
          {meal.cookTime && <span className="badge badge-cook">Cook {meal.cookTime}</span>}
        </span>
        {meal.kcal > 0 && (
          <span className="meal-kcal" id={kcalId}>
            {fmt(meal.kcal)} <span className="meal-kcal-unit">kcal</span>
          </span>
        )}
        <button
          type="button"
          className="meal-toggle"
          aria-expanded={expanded}
          aria-controls={detailsId}
          aria-describedby={meal.kcal > 0 ? `${metaId} ${kcalId}` : metaId}
          onClick={() => setExpanded(!expanded)}
        >
          {meal.name}
        </button>
        {members.length > 0 && (
          <div className="reactions">
            <div
              className="reaction-icons"
              role="group"
              aria-label={selected ? `Reaction for ${selected.displayName}` : "Reaction"}
            >
              {REACTION_VALUES.map((value) => {
                const word = value === "like" ? "Like" : "Dislike";
                return (
                  <button
                    key={value}
                    type="button"
                    className={`reaction-choice reaction-${value}`}
                    aria-label={selected ? `${word} for ${selected.displayName}` : word}
                    aria-pressed={selected ? valueOf(selected.id) === value : undefined}
                    disabled={selected ? busy : false}
                    onClick={(event) => {
                      if (selected) choose(value, event);
                      else {
                        memberStore.kept.set(meal.id, value);
                        focusMemberSelector(event);
                      }
                    }}
                  >
                    <svg className="reaction-glyph" viewBox="0 0 24 24" width="20" height="20" aria-hidden="true" focusable="false">
                      {REACTION_ICONS[value].map((d) => (
                        <path key={d} d={d} />
                      ))}
                    </svg>
                  </button>
                );
              })}
            </div>
            <div role="status" className="reaction-status">
              {failed && <p className="reaction-message">Couldn't save. Try again.</p>}
            </div>
          </div>
        )}
      </div>
      {expanded && (
        <div className="meal-details" id={detailsId}>
          <p className="meal-desc">{meal.description}</p>
          <div className="macros">
            {macros.map((m) => (
              <span key={m.label} className={`macro ${m.cls}`}>
                {m.label} {fmt(m.value)}g
              </span>
            ))}
          </div>
          {meal.steps.length > 0 && (
            <div className="steps-block">
              <div className="steps-title">Instructions</div>
              <ol className="steps">
                {meal.steps.map((step) => (
                  <li key={step.id}>{step.text}</li>
                ))}
              </ol>
            </div>
          )}
          {meal.tip && (
            <div className="tip">
              <span className="tip-label">
                <Shape kind="circle" />
                Tip
              </span>
              <span>{meal.tip}</span>
            </div>
          )}
          {sentence !== "" && <p className="reaction-summary">{sentence}</p>}
        </div>
      )}
    </div>
  );
}

function ShoppingListCard({ list, ticks, onToggle }) {
  const [expanded, setExpanded] = useState(false);
  const bodyId = `shop-${list.id}`;
  return (
    <div className={`shop${expanded ? " is-open" : ""}`}>
      <button
        type="button"
        className="shop-toggle"
        aria-expanded={expanded}
        aria-controls={bodyId}
        onClick={() => setExpanded(!expanded)}
      >
        <span className="shop-head">
          <span className="shop-main">
            <span className="band-label">
              <Shape kind="square" />
              Shopping
            </span>
            <span className="shop-label">{list.label}</span>
            {list.note !== null && <span className="shop-note">{list.note}</span>}
          </span>
          <span className="shop-indicator" aria-hidden="true">
            {expanded ? "−" : "+"}
          </span>
        </span>
      </button>
      {expanded && (
        <div className="shop-body" id={bodyId}>
          {list.categories.length === 0 && <p className="shop-empty">No shopping items.</p>}
          {list.categories.map((cat) => (
            <div key={cat.id} className="shop-cat">
              <div className="shop-cat-name">{cat.name}</div>
              {cat.items.length > 0 && (
                <ul className="shop-items">
                  {cat.items.map((item) => (
                    <li key={item.id}>
                      <label className="shop-item">
                        <input
                          type="checkbox"
                          className="shop-check"
                          checked={isTicked(ticks, item)}
                          onChange={() => onToggle(item)}
                        />
                        <span className="shop-item-text">{item.text}</span>
                      </label>
                    </li>
                  ))}
                </ul>
              )}
            </div>
          ))}
        </div>
      )}
    </div>
  );
}

function PrepCard({ session }) {
  const [expanded, setExpanded] = useState(false);
  const bodyId = `prep-${session.id}`;
  return (
    <div className={`prep${expanded ? " is-open" : ""}`}>
      <button
        type="button"
        className="prep-toggle"
        aria-expanded={expanded}
        aria-controls={bodyId}
        onClick={() => setExpanded(!expanded)}
      >
        <span className="prep-head">
          <span className="prep-main">
            <span className="band-label">
              <Shape kind="triangle" />
              Prep
            </span>
            <span className="prep-title">{session.title}</span>
            {session.covers !== null && <span className="prep-covers">{session.covers}</span>}
          </span>
          <span className="prep-indicator" aria-hidden="true">
            {expanded ? "−" : "+"}
          </span>
        </span>
      </button>
      {expanded && (
        <div className="prep-body" id={bodyId}>
          {session.tasks.map((task) => (
            <div key={task.id} className="prep-task">
              <div className="prep-task-head">
                <span className="prep-task-name">{task.name}</span>
                <span className="prep-task-time">{task.time}</span>
              </div>
              <p className="prep-task-instructions">{task.instructions}</p>
            </div>
          ))}
        </div>
      )}
    </div>
  );
}

function Reminder({ reminder }) {
  return (
    <div className="reminder">
      {reminder.icon !== null && <span className="reminder-icon">{reminder.icon}</span>}
      <div>
        <div className="reminder-title">{reminder.title}</div>
        {reminder.body !== null && <div className="reminder-body">{reminder.body}</div>}
      </div>
    </div>
  );
}

// A step to the previous or next day. A target without a valid date path is shown disabled and is not a link.
function DayStep({ target, label, children }) {
  if (!hasDatePath(target)) {
    return (
      <a className="day-step is-disabled" aria-disabled="true" aria-label={label}>
        {children}
      </a>
    );
  }
  return (
    <a className="day-step" href={datePath(target)} aria-label={label}>
      {children}
    </a>
  );
}

// The header, the day row whose heading toggles the calendar, the calendar, the page content and the footer.
function DayShell({ page, week, heading, subtitle, date, children }) {
  const [open, setOpen] = useState(false);
  const dayNum = dayNumber(date);
  const dayHeading = formatDayHeading(dayNum);
  return (
    <div className="app">
      <Header title={heading} subtitle={subtitle}>
        {/* Today link: the server's today, never the browser's clock; absent on today's own page. */}
        {page.displayedDate !== page.today && (
          <a className="all-weeks today-link" href={"/" + page.today}>
            Today
          </a>
        )}
      </Header>
      <div className="day-row">
        <DayStep target={dayNum - 1} label="Previous day">
          ‹
        </DayStep>
        <h2 className="day-heading">
          <button
            type="button"
            className="day-toggle"
            aria-expanded={open}
            aria-controls="calendar"
            aria-label={`${dayHeading}, calendar`}
            onClick={() => setOpen(!open)}
          >
            {dayHeading}
          </button>
        </h2>
        <DayStep target={dayNum + 1} label="Next day">
          ›
        </DayStep>
      </div>
      <Calendar open={open} page={page} week={week} />
      {children}
      <ThemeToggle from={datePath(dayNum)} keepAwake />
    </div>
  );
}

function MealPlan({ page }) {
  const data = page.document;
  const day = data.days.find((d) => d.date === page.displayedDate);
  // A session shows on the day of its weekday; a session without tasks has nothing to show.
  const prepSessions = data.prepSessions.filter((s) => s.weekday === day.weekday && s.tasks.length > 0);
  const listsById = new Map(data.shoppingLists.map((l) => [l.id, l]));
  const hasTasks = day.shoppingListIds.length > 0 || prepSessions.length > 0 || day.reminder !== null;
  // Known members: the footer's list once it has loaded, the page's until then.
  const memberState = useMemberState();
  const known = memberState.members ?? page.members;
  // Confirmed reactions of the week, as `{ mealId, memberId, value }`; a write changes one pair.
  const [reactions, setReactions] = useState(page.reactions);
  const setReaction = (mealId, memberId, value) =>
    setReactions((list) => {
      const rest = list.filter((r) => !(r.mealId === mealId && r.memberId === memberId));
      return value === null ? rest : [...rest, { mealId, memberId, value }];
    });
  const [ticks, setTicks] = useState(() => (data.shoppingLists.length > 0 ? loadTicks(page.today) : {}));
  const toggleTick = (item) => {
    const next = { ...ticks };
    if (isTicked(ticks, item)) delete next[item.id];
    else next[item.id] = { text: item.text, at: page.today };
    saveTicks(next);
    setTicks(next);
  };
  return (
    <DayShell
      page={page}
      week={data.week}
      heading={`Meal Plan: ${formatDateRange(data.week)}`}
      subtitle={data.week.subtitle}
      date={page.displayedDate}
    >
      {day.meals.length === 0 ? (
        <p className="empty">No meals planned for this day.</p>
      ) : (
        <>
          <DaySummary meals={day.meals} />
          <div className="meals">
            {day.meals.map((meal) => (
              <MealCard
                key={meal.id}
                meal={meal}
                members={known}
                selectedId={memberState.selectedId}
                rows={reactions.filter((r) => r.mealId === meal.id)}
                onReaction={setReaction}
              />
            ))}
          </div>
        </>
      )}
      {hasTasks && (
        <div className="tasks">
          {day.shoppingListIds.map((listId) => (
            <ShoppingListCard key={listId} list={listsById.get(listId)} ticks={ticks} onToggle={toggleTick} />
          ))}
          {prepSessions.length > 0 && (
            <>
              {data.week.prepIntro !== null && <p className="prep-intro">{data.week.prepIntro}</p>}
              {prepSessions.map((s) => (
                <PrepCard key={s.id} session={s} />
              ))}
            </>
          )}
          {day.reminder !== null && <Reminder reminder={day.reminder} />}
        </div>
      )}
    </DayShell>
  );
}

// The header: the page title, then the subtitle and any links. With neither, the row is not rendered.
// `back` is an optional link above the title: `{ href, label }`.
function Header({ title, subtitle, back = null, children }) {
  return (
    <div className="header">
      {back !== null && (
        <a className="back-link" href={back.href}>
          {back.label}
        </a>
      )}
      <h1 className="title">{title}</h1>
      {(subtitle || children) && (
        <div className="header-meta">
          {subtitle && <p className="subtitle">{subtitle}</p>}
          {children}
        </div>
      )}
    </div>
  );
}

// A page without a day row: the content, then the theme toggle.
function Shell({ from = null, children }) {
  return (
    <div className="app">
      {children}
      <ThemeToggle from={from} />
    </div>
  );
}

// Proleptic Gregorian dates as day numbers (0 = 1970-01-01), integer arithmetic only: no Date, so the browser's
// timezone does not matter and years 0-99 are not mapped to 1900-1999.
function daysFromCivil(year, month, day) {
  const y = month <= 2 ? year - 1 : year;
  const era = Math.floor(y / 400);
  const yoe = y - era * 400;
  const doy = Math.floor((153 * (month > 2 ? month - 3 : month + 9) + 2) / 5) + day - 1;
  const doe = yoe * 365 + Math.floor(yoe / 4) - Math.floor(yoe / 100) + doy;
  return era * 146097 + doe - 719468;
}

function civilFromDays(days) {
  const z = days + 719468;
  const era = Math.floor(z / 146097);
  const doe = z - era * 146097;
  const yoe = Math.floor((doe - Math.floor(doe / 1460) + Math.floor(doe / 36524) - Math.floor(doe / 146096)) / 365);
  const doy = doe - (365 * yoe + Math.floor(yoe / 4) - Math.floor(yoe / 100));
  const mp = Math.floor((5 * doy + 2) / 153);
  const day = doy - Math.floor((153 * mp + 2) / 5) + 1;
  const month = mp < 10 ? mp + 3 : mp - 9;
  return [yoe + era * 400 + (month <= 2 ? 1 : 0), month, day];
}

function dayNumber(iso) {
  const [y, m, d] = iso.split("-").map(Number);
  return daysFromCivil(y, m, d);
}

// 0 = Monday (1970-01-01 was a Thursday).
function weekdayIndex(days) {
  return (((days + 3) % 7) + 7) % 7;
}

const MIN_DAY = daysFromCivil(1, 1, 1);
const MAX_DAY = daysFromCivil(9999, 12, 31);

const MONTH_NAMES = [
  "January", "February", "March", "April", "May", "June",
  "July", "August", "September", "October", "November", "December",
];

function paddedYear(year) {
  return String(year).padStart(4, "0");
}

function twoDigits(n) {
  return String(n).padStart(2, "0");
}

// A day number as "YYYY-MM-DD", the year zero-padded to four digits.
function isoDate(days) {
  const [y, m, d] = civilFromDays(days);
  return `${paddedYear(y)}-${twoDigits(m)}-${twoDigits(d)}`;
}

// The page path of a day, "/2026-11-11".
function datePath(days) {
  return "/" + isoDate(days);
}

// A date path needs a representable ISO week: its Monday from 0001-01-01 and its Sunday up to 9999-12-31.
function hasDatePath(days) {
  const monday = days - weekdayIndex(days);
  return monday >= MIN_DAY && monday + 6 <= MAX_DAY;
}

// "Wednesday, November 11": full names, no year.
function formatDayHeading(days) {
  const [, month, day] = civilFromDays(days);
  return `${WEEKDAY_NAMES[weekdayIndex(days)]}, ${MONTH_NAMES[month - 1]} ${day}`;
}

// The Monday-first ISO week that starts on `monday`: its ISO year and number (the Thursday decides the year).
function isoWeekOf(monday) {
  const [isoYear] = civilFromDays(monday + 3);
  return { isoYear, isoWeek: Math.floor((monday + 3 - daysFromCivil(isoYear, 1, 1)) / 7) + 1 };
}

// The day whose month the calendar opens on: today when no date is displayed, the displayed date on a date page
// (`/YYYY-MM-DD`), otherwise the Thursday of the displayed week.
function initialMonthDay(page, week) {
  if (page.displayedDate === null) return dayNumber(page.today);
  if (/^\/\d{4}-\d{2}-\d{2}$/.test(window.location.pathname)) return dayNumber(page.displayedDate);
  return dayNumber(week.startDate) + 3;
}

function Calendar({ open, page, week }) {
  const { today, plannedWeeks, markedDays, displayedDate } = page;
  const [shown, setShown] = useState(() => {
    const [year, month] = civilFromDays(initialMonthDay(page, week));
    return { year, month };
  });
  const { year, month } = shown;
  const step = (delta) => {
    const index = shown.year * 12 + shown.month - 1 + delta;
    setShown({ year: Math.floor(index / 12), month: (index % 12) + 1 });
  };
  const planned = new Set(plannedWeeks.map((w) => `${w.isoYear}-${w.isoWeek}`));
  const marks = new Map(markedDays.map((d) => [d.date, d]));
  const todayDay = dayNumber(today);
  const first = daysFromCivil(year, month, 1);
  const last = daysFromCivil(month === 12 ? year + 1 : year, month === 12 ? 1 : month + 1, 1) - 1;
  const rows = [];
  for (let monday = first - weekdayIndex(first); monday <= last; monday += 7) {
    rows.push(monday);
  }
  return (
    <section id="calendar" className={open ? "calendar is-open" : "calendar"} aria-label="Calendar">
      <div className="cal-nav">
        <button
          type="button"
          className="cal-step"
          aria-label="Previous month"
          disabled={year === 1 && month === 1}
          onClick={() => step(-1)}
        >
          ‹
        </button>
        <div className="cal-title">
          {MONTH_NAMES[month - 1]} {paddedYear(year)}
        </div>
        <button
          type="button"
          className="cal-step"
          aria-label="Next month"
          disabled={year === 9999 && month === 12}
          onClick={() => step(1)}
        >
          ›
        </button>
      </div>
      <div className="cal-head" aria-hidden="true">
        <span className="cal-wk">Wk</span>
        {["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"].map((d) => (
          <span key={d} className="cal-cell">
            {d}
          </span>
        ))}
      </div>
      {rows.map((monday) => {
        const iso = isoWeekOf(monday);
        const isPlanned = planned.has(`${iso.isoYear}-${iso.isoWeek}`);
        // A week that cannot be a path (the last row of December 9999) shows its dates but links none.
        const linked = hasDatePath(monday);
        const cells = [
          <span key="wk" className="cal-wk">
            {isPlanned && <span className="cal-dot" aria-hidden="true"></span>}
            {iso.isoWeek}
          </span>,
        ];
        for (let i = 0; i < 7; i++) {
          const day = monday + i;
          const [y, m, d] = civilFromDays(day);
          const cls = ["cal-cell"];
          if (y !== year || m !== month) cls.push("cal-out");
          if (day === todayDay) cls.push("cal-today");
          if (!linked) {
            cells.push(
              <span key={i} className={cls.join(" ")}>
                {d}
              </span>,
            );
            continue;
          }
          const date = isoDate(day);
          const mark = marks.get(date);
          const names = [];
          if (mark && mark.shopping) names.push("shopping");
          if (mark && mark.prep) names.push("prep");
          const selected = date === displayedDate;
          if (selected) cls.push("cal-selected");
          cells.push(
            <a
              key={i}
              className={cls.join(" ")}
              href={`/${date}`}
              aria-label={[`${WEEKDAY_NAMES[i]}, ${MONTH_NAMES[m - 1]} ${d}, ${paddedYear(y)}`, ...names].join(", ")}
              aria-current={selected ? "page" : undefined}
            >
              {d}
              {names.length > 0 && (
                <span className="cal-marks" aria-hidden="true">
                  {mark.shopping && <span className="cal-mark cal-mark-shopping"></span>}
                  {mark.prep && <span className="cal-mark cal-mark-prep"></span>}
                </span>
              )}
            </a>,
          );
        }
        const cls = ["cal-row"];
        if (isPlanned) cls.push("cal-planned");
        return (
          <div key={monday} className={cls.join(" ")}>
            {cells}
          </div>
        );
      })}
    </section>
  );
}

// Invalid pages: the message and its link, then the calendar, always shown.
function CalendarPage({ page, children }) {
  return (
    <div className="app">
      <Header title="Meal Plan" />
      {children}
      <Calendar open={true} page={page} week={null} />
      <ThemeToggle />
    </div>
  );
}

function Nav({ links }) {
  return (
    <nav className="nav">
      {links.map((l) => (
        <a key={l.href} className="nav-link" href={l.href}>
          {l.label}
        </a>
      ))}
    </nav>
  );
}

const THIS_WEEK = { href: "/", label: "This week" };

// "/2026", zero-padded like week URLs ("/0001").
function yearPath(year) {
  return "/" + String(year).padStart(4, "0");
}

function WeekList({ weeks }) {
  return (
    <ul className="week-list">
      {weeks.map((w) => (
        <li key={w.path}>
          <a className="week-link" href={w.path}>
            <span className="week-link-title">
              Week {w.isoWeek}
              <span className="week-link-year"> · {w.isoYear}</span>
            </span>
            <span className="week-link-range">{formatRangeWithYear(w.startDate, w.endDate)}</span>
            <span className="week-link-arrow" aria-hidden="true">
              ›
            </span>
          </a>
        </li>
      ))}
    </ul>
  );
}

function MissingWeek({ page }) {
  return (
    <DayShell
      page={page}
      week={page.week}
      heading={`Meal Plan: ${formatRangeWithYear(page.week.startDate, page.week.endDate)}`}
      date={page.displayedDate}
    >
      <p className="empty">No meal plan for this week yet.</p>
    </DayShell>
  );
}

function YearPage({ page }) {
  return (
    <Shell from={yearPath(page.year)}>
      <Header title={`Meal Plan: ${page.year}`}>
        {page.previousYear !== null && (
          <a className="all-weeks" href={yearPath(page.previousYear)}>
            ← {page.previousYear}
          </a>
        )}
        <a className="all-weeks" href={THIS_WEEK.href}>
          {THIS_WEEK.label}
        </a>
        {page.nextYear !== null && (
          <a className="all-weeks" href={yearPath(page.nextYear)}>
            {page.nextYear} →
          </a>
        )}
      </Header>
      {page.weeks.length === 0 ? (
        <p className="empty">No meal plans available yet.</p>
      ) : (
        <WeekList weeks={page.weeks} />
      )}
    </Shell>
  );
}

function InvalidWeek({ page }) {
  return (
    <CalendarPage page={page}>
      <p className="empty">Invalid week.</p>
      <Nav links={[THIS_WEEK]} />
    </CalendarPage>
  );
}

function InvalidDate({ page }) {
  return (
    <CalendarPage page={page}>
      <p className="empty">Invalid date.</p>
      <Nav links={[THIS_WEEK]} />
    </CalendarPage>
  );
}

function Unavailable() {
  return (
    <Shell>
      <Header title="Meal Plan" />
      <p className="empty">Meal plans are temporarily unavailable.</p>
      <Nav links={[{ href: "/", label: "Try again" }]} />
    </Shell>
  );
}

const SECTION_HINTS = {
  household: "Who eats, portions and dietary restrictions.",
  food: "Likes, dislikes and cuisines.",
  kitchen: "Equipment, storage and limitations.",
  planning: "Cooking time, shopping, budget, leftovers and batch prep.",
  other: "Anything else worth knowing.",
};

// One profile section. Read mode shows the title, an Edit button and the saved text (or the hint while it's empty);
// Edit opens the text field in place, with Save and Cancel. One live region ends the section in both modes, for the
// save status, an error or the conflict notice. `saved` is the last saved text and revision; `onSaved` reports a new
// one to the page.
function ProfileSection({ section, saved, onSaved }) {
  const { key, title } = section;
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState(saved.text);
  const [busy, setBusy] = useState(false);
  // What the live region shows: null, "saved", "error" or { text, revision } (a conflict with the saved section).
  const [status, setStatus] = useState(null);
  // Where focus goes after the next render: the field after opening, the Edit button after closing.
  const [focusTarget, setFocusTarget] = useState(null);
  const editRef = useRef(null);
  const fieldRef = useRef(null);
  const fieldId = `profile-${key}`;
  const hintId = `${fieldId}-hint`;
  const conflict = status !== null && typeof status === "object" ? status : null;

  useEffect(() => {
    if (focusTarget === "field" && fieldRef.current) fieldRef.current.focus();
    if (focusTarget === "edit" && editRef.current) editRef.current.focus();
    if (focusTarget !== null) setFocusTarget(null);
  }, [focusTarget]);

  const open = () => {
    setDraft(saved.text);
    setStatus(null);
    setEditing(true);
    setFocusTarget("field");
  };
  const close = (next) => {
    setEditing(false);
    setStatus(next);
    setFocusTarget("edit");
  };
  const save = async (revision) => {
    setBusy(true);
    try {
      const response = await fetch("/api/profile/" + key, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ text: draft, expectedRevision: revision }),
      });
      if (response.status === 200) {
        const next = await response.json();
        onSaved(key, next);
        close("saved");
      } else if (response.status === 409) {
        const { current } = await response.json();
        setStatus({ text: current.text, revision: current.revision });
      } else {
        setStatus("error");
      }
    } catch (e) {
      setStatus("error");
    } finally {
      setBusy(false);
    }
  };
  const useSaved = () => {
    onSaved(key, { text: conflict.text, revision: conflict.revision });
    close(null);
  };

  return (
    <section className="field" data-key={key}>
      {editing ? (
        <>
          <label className="field-title" htmlFor={fieldId}>
            {title}
          </label>
          <p className="field-hint" id={hintId}>
            {SECTION_HINTS[key]}
          </p>
          <textarea
            id={fieldId}
            ref={fieldRef}
            className="text-field"
            rows={4}
            value={draft}
            aria-describedby={hintId}
            onChange={(e) => {
              setDraft(e.target.value);
              setStatus(conflict);
            }}
          />
          {conflict === null && (
            <div className="field-actions">
              <button type="button" className="button" disabled={busy || draft === saved.text} onClick={() => save(saved.revision)}>
                Save
              </button>
              <button type="button" className="button" disabled={busy} onClick={() => close(null)}>
                Cancel
              </button>
            </div>
          )}
        </>
      ) : (
        <>
          <div className="field-row">
            <h2 className="field-title">{title}</h2>
            <button type="button" className="button" ref={editRef} aria-label={`Edit ${title}`} onClick={open}>
              Edit
            </button>
          </div>
          {saved.text !== "" ? <p className="field-text">{saved.text}</p> : <p className="field-hint">{SECTION_HINTS[key]}</p>}
        </>
      )}
      <div role="status" className={status === "saved" || status === null ? "field-status" : "field-status is-notice"}>
        {status === "saved" && "Saved."}
        {status === "error" && <p className="notice">Couldn't save. Try again.</p>}
        {conflict !== null && (
          <div className="notice">
            <p>This section was changed elsewhere.</p>
            {conflict.text !== "" ? (
              <p className="notice-text">{conflict.text}</p>
            ) : (
              <p className="notice-text notice-empty">The saved version is empty.</p>
            )}
            <div className="notice-actions">
              <button type="button" className="button" disabled={busy} onClick={() => save(conflict.revision)}>
                Keep mine
              </button>
              <button type="button" className="button" disabled={busy} onClick={useSaved}>
                Use saved
              </button>
            </div>
          </div>
        )}
      </div>
    </section>
  );
}

// "Back to Wednesday, November 11", "Back to 2026" or "Back to today".
function backLabel(back) {
  if (back.kind === "day") return "Back to " + formatDayHeading(dayNumber(back.date));
  if (back.kind === "year") return `Back to ${back.year}`;
  return "Back to today";
}

function ProfilePage({ page }) {
  const [saved, setSaved] = useState(() => Object.fromEntries(page.sections.map((s) => [s.key, s])));
  const onSaved = (key, next) => setSaved((all) => ({ ...all, [key]: { ...all[key], text: next.text, revision: next.revision } }));
  return (
    <div className="app">
      <Header title="Household" back={{ href: page.back.href, label: backLabel(page.back) }} />
      <div className="fields">
        {page.sections.map((s) => (
          <ProfileSection key={s.key} section={s} saved={saved[s.key]} onSaved={onSaved} />
        ))}
      </div>
      <ThemeToggle profileLink={false} />
    </div>
  );
}

function App({ page }) {
  switch (page.kind) {
    case "profile":
      return <ProfilePage page={page} />;
    case "week":
      return <MealPlan page={page} />;
    case "missing":
      return <MissingWeek page={page} />;
    case "year":
      return <YearPage page={page} />;
    case "invalid":
      return <InvalidWeek page={page} />;
    case "invalidDate":
      return <InvalidDate page={page} />;
    default:
      return <Unavailable />;
  }
}

const page = JSON.parse(document.getElementById("sous-page").textContent);
ReactDOM.createRoot(document.getElementById("root")).render(<App page={page} />);
