#!/usr/bin/env python3
"""Drives the app's window on a private X display (Xvfb) with XTest input,
for scripts/screenshot.sh with INPUT=steps. Never point it at the desktop's
display: screenshot.sh runs it with DISPLAY set to its own Xvfb.

    interact.py window              prints the app's window id once its first frame shows
    interact.py shown               succeeds if a window shows now
    interact.py run STEPS WINDOW OUT NAME
    interact.py own-clipboard TYPE PATH   holds the clipboard (what `copy` runs)

STEPS is a text file, one step a line; `#` starts a comment. Coordinates are
in the window, from its top left, in pixels:

    wait 500                  milliseconds, for cases with no observable condition
    window                    wait for this window to be mapped and painted
    text some text            wait for a visible accessibility name matching the text
    notext some text          wait for it to be absent from the accessibility tree
    textcount N some text     wait for exactly N matches in the accessibility tree
    textmatch regex           wait for an accessibility name matching the entire regex
    enabled name              wait for an enabled accessible button with this name
    disabled name             wait for a disabled accessible button with this name
    move 120 40
    click 120 40              left button; `rclick` right, `dclick` double
    click Release check       ... in the middle of the one visible accessible node with that
                              name, once there is one (where a layout may move it)
    click last Review CR-1    ... of the lowest of the visible nodes with that name, as the
                              newest message's link where earlier ones read the same
    drag 100 200 300 200      press, move, release
    scroll 600 400 3          wheel down 3 notches (negative: up)
    hscroll 600 400 3         wheel right 3 notches (negative: left)
    key ctrl+f                one or more chords: `key Return`, `key shift+Tab Escape`
    type hello world          the rest of the line, as typed (US layout)
    shot after-click          a screenshot now, as OUT/NAME-after-click.png
    clipboard some text       fails unless the clipboard holds the text
    copy TYPE PATH            puts the file's bytes on the clipboard as TYPE (`image/png`,
                              `UTF8_STRING` for text), for a later paste; $PROJECT works
    drop X Y PATH...          drags the files from outside onto that point and drops them

Condition checks poll for up to 5 seconds by default, longer in proportion (up to
four times) while the machine's load is above its CPU count.
Prefix a step with `within SECONDS` for a longer wait, e.g. `within 30 item Done.`.
`unchanged`, `nofile` and `nolog` are checked once.

Other checks (the app saves in the background):

    settled [X Y W H]         waits for the window (or a region of it) to stop changing: work
                              the app finishes in the background (a diff's highlighting, a
                              list filling in) shows before a click or a comparison
    mark                      remembers the window once it has settled (or as it is after
                              the wait, when something keeps moving, such as a spinner)
    changed X Y W H           fails unless that region changed since `mark`
    unchanged X Y W H         fails if it did
    restored X Y W H          waits for the region to match the mark again
    sql SELECT ... => value   the first column of the first row in the app's hub.db
    entity KIND a.b=value ... an entity of KIND in hub.db has every field (a dotted path
                              into its JSON, numbers index lists; strings as they are, others as JSON) equal to
                              its value; quote values with spaces: title="Fix it"
    noentity KIND a.b=value   no entity of KIND has them all
    item text                 an item of a thread's conversation holds the text
    noitem text               none does
    file GLOB text            a file matching GLOB (under the app's XDG folders, or
                              absolute; $PROJECT works) holds the text
    nofile GLOB               no file matches
    log text                  the app's log (its output, or its log files) has the text
    nolog text                the app's log hasn't it (checked once, not retried)
    sh command                runs in a shell (with $PROJECT, $XDG and $HUB); fails on a
                              nonzero status

In check-ui, `# setup:` commands run before launch and share the fixture's HOME
and Git config with the app and each `sh` step.

`restart` and `crash` (handled by scripts/screenshot.sh) stop the app using
SIGTERM and SIGKILL respectively, then start it again on the same data.

A step that fails stops the run with its line number, and the exit status is 1.
"""

import ctypes as c
import glob
import json
import os
import shlex
import sqlite3
import subprocess
import sys
import time

POLL_TIMEOUT = 5.0
POLL_INTERVAL = 0.1
# Two grabs this far apart that match mean the window has settled: longer than a frame
# under load, shorter than half a caret blink.
SETTLE_GAP = 0.25

x11 = c.CDLL("libX11.so.6")
xtst = c.CDLL("libXtst.so.6")
P, I, U, L, CHAR = c.c_void_p, c.c_int, c.c_uint, c.c_ulong, c.c_char_p


def api(lib, name, returns, *args):
    func = getattr(lib, name)
    func.restype = returns
    func.argtypes = args
    return func


open_display = api(x11, "XOpenDisplay", P, CHAR)
default_root = api(x11, "XDefaultRootWindow", L, P)
query_tree = api(x11, "XQueryTree", I, P, L, P, P, P, P)
free = api(x11, "XFree", I, P)
fetch_name = api(x11, "XFetchName", I, P, L, P)
intern = api(x11, "XInternAtom", L, P, CHAR, I)
get_property = api(x11, "XGetWindowProperty", I, P, L, L, c.c_long, c.c_long, I, L, P, P, P, P, P)
translate = api(x11, "XTranslateCoordinates", I, P, L, L, I, I, P, P, P)
set_focus = api(x11, "XSetInputFocus", I, P, L, I, L)
raise_window = api(x11, "XRaiseWindow", I, P, L)
sync = api(x11, "XSync", I, P, I)
keysym_of = api(x11, "XStringToKeysym", L, CHAR)
keycode_of = api(x11, "XKeysymToKeycode", U, P, L)
motion = api(xtst, "XTestFakeMotionEvent", I, P, I, I, I, L)
button = api(xtst, "XTestFakeButtonEvent", I, P, U, I, L)
key_event = api(xtst, "XTestFakeKeyEvent", I, P, U, I, L)


class WindowAttributes(c.Structure):
    _fields_ = [("x", I), ("y", I), ("width", I), ("height", I), ("border_width", I), ("depth", I),
                ("visual", P), ("root", L), ("class", I), ("bit_gravity", I), ("win_gravity", I),
                ("backing_store", I), ("backing_planes", L), ("backing_pixel", L), ("save_under", I),
                ("colormap", L), ("map_installed", I), ("map_state", I), ("all_event_masks", c.c_long),
                ("your_event_mask", c.c_long), ("do_not_propagate_mask", c.c_long),
                ("override_redirect", I), ("screen", P)]


get_image = api(x11, "XGetImage", P, P, L, I, I, U, U, L, I)
get_pixel = api(x11, "XGetPixel", L, P, I, I)
destroy_image = api(x11, "XDestroyImage", I, P)
attributes_of = api(x11, "XGetWindowAttributes", I, P, L, P)
display = open_display(None)
if not display:
    sys.exit("interact.py: can't open the display")
root = default_root(display)

# Modifier names as chords spell them, and their keysyms.
MODIFIERS = {"ctrl": "Control_L", "control": "Control_L", "shift": "Shift_L", "alt": "Alt_L",
             "super": "Super_L", "meta": "Meta_L"}
# Characters `type` types, by keysym name, and whether they need Shift (US layout).
NAMED = {" ": "space", "\n": "Return", "\t": "Tab", "-": "minus", "=": "equal", "[": "bracketleft",
         "]": "bracketright", "\\": "backslash", ";": "semicolon", "'": "apostrophe", ",": "comma",
         ".": "period", "/": "slash", "`": "grave"}
SHIFTED = {"~": "grave", "!": "1", "@": "2", "#": "3", "$": "4", "%": "5", "^": "6", "&": "7", "*": "8",
           "(": "9", ")": "0", "_": "minus", "+": "equal", "{": "bracketleft", "}": "bracketright",
           "|": "backslash", ":": "semicolon", '"': "apostrophe", "<": "comma", ">": "period", "?": "slash"}


def settle(seconds=0.16):
    sync(display, 0)
    time.sleep(seconds)


def name_of(window):
    name = P()
    if fetch_name(display, window, c.byref(name)) and name.value:
        text = c.string_at(name).decode(errors="replace")
        free(name)
        return text
    return ""


def children(window):
    root_out, parent, kids, count = L(), L(), P(), U()
    if not query_tree(display, window, c.byref(root_out), c.byref(parent), c.byref(kids), c.byref(count)):
        return []
    found = [c.cast(kids, c.POINTER(L))[i] for i in range(count.value)] if kids.value else []
    if kids.value:
        free(kids)
    return found


def viewable(window):
    attributes = WindowAttributes()
    return attributes_of(display, window, c.byref(attributes)) and attributes.map_state == 2 \
        and attributes.width > 100 and attributes.height > 100


def painted(window):
    """X11 maps the window before drawing. Sample its center scanline for the first frame."""
    attr = WindowAttributes()
    if not attributes_of(display, window, c.byref(attr)) or attr.map_state != 2:
        return False
    image = get_image(display, window, 0, attr.height // 2, attr.width, 1, L(-1), 2)
    if not image:
        return False
    try:
        return any(get_pixel(image, x, 0) for x in range(0, attr.width, 20))
    finally:
        destroy_image(image)


def find_window(timeout=POLL_TIMEOUT):
    """Wait for Agent Hub to be mapped and painted on this run's private display."""
    deadline = time.monotonic() + timeout
    while True:
        for window in children(root):
            if viewable(window) and name_of(window) == "Agent Hub" and painted(window):
                return window
        if time.monotonic() >= deadline:
            return None
        time.sleep(POLL_INTERVAL)


def origin(window):
    x, y, child = I(), I(), L()
    translate(display, window, root, 0, 0, c.byref(x), c.byref(y), c.byref(child))
    return x.value, y.value


def keycode(name):
    code = keycode_of(display, keysym_of(name.encode()))
    if not code:
        raise ValueError(f"no key {name!r}")
    return code


def chord(text):
    """Presses the keys of `ctrl+shift+n`, modifiers first, and lets them go in reverse."""
    parts = text.split("+") if text != "+" else ["plus"]
    codes = [keycode(MODIFIERS.get(part.lower(), part)) for part in parts]
    for code in codes:
        key_event(display, code, 1, 0)
    for code in reversed(codes):
        key_event(display, code, 0, 0)
    settle(0.08)


def type_text(text):
    for char in text:
        if char in SHIFTED:
            chord(f"shift+{SHIFTED[char]}")
        elif char.isascii() and char.isupper():
            chord(f"shift+{char.lower()}")
        else:
            chord(NAMED.get(char, char))


def clipboard_text():
    selection, target, holder = (intern(display, name, 0) for name in (b"CLIPBOARD", b"UTF8_STRING", b"INTERACT"))
    requester = api(x11, "XCreateSimpleWindow", L, P, L, I, I, U, U, U, L, L)(display, root, 0, 0, 1, 1, 0, 0, 0)
    api(x11, "XConvertSelection", I, P, L, L, L, L, L)(display, selection, target, holder, requester, 0)
    settle(0.3)
    kind, form, count, remains, data = L(), I(), L(), L(), P()
    got = get_property(display, requester, holder, 0, 1 << 16, 0, target, c.byref(kind), c.byref(form),
                       c.byref(count), c.byref(remains), c.byref(data))
    if got != 0 or not data.value:
        return ""
    return c.string_at(data, count.value).decode(errors="replace")


# Serving a selection, as the clipboard's owner or a drag's source.
SELECTION_CLEAR, SELECTION_REQUEST, SELECTION_NOTIFY, CLIENT_MESSAGE = 29, 30, 31, 33


class SelectionRequest(c.Structure):
    _fields_ = [("type", I), ("serial", L), ("send_event", I), ("display", P), ("owner", L), ("requestor", L),
                ("selection", L), ("target", L), ("property", L), ("time", L)]


class SelectionNotify(c.Structure):
    _fields_ = [("type", I), ("serial", L), ("send_event", I), ("display", P), ("requestor", L),
                ("selection", L), ("target", L), ("property", L), ("time", L)]


class ClientMessage(c.Structure):
    _fields_ = [("type", I), ("serial", L), ("send_event", I), ("display", P), ("window", L),
                ("message_type", L), ("format", I), ("data", c.c_long * 5)]


class XEvent(c.Union):
    _fields_ = [("type", I), ("request", SelectionRequest), ("notify", SelectionNotify),
                ("message", ClientMessage), ("pad", c.c_long * 24)]


create_window = api(x11, "XCreateSimpleWindow", L, P, L, I, I, U, U, U, L, L)
set_owner = api(x11, "XSetSelectionOwner", I, P, L, L, L)
owner_of = api(x11, "XGetSelectionOwner", L, P, L)
pending = api(x11, "XPending", I, P)
next_event = api(x11, "XNextEvent", I, P, P)
send_event = api(x11, "XSendEvent", I, P, L, I, c.c_long, P)
change_property = api(x11, "XChangeProperty", I, P, L, L, L, I, I, P, I)
flush = api(x11, "XFlush", I, P)


def owning(selection):
    """A new connection and window owning `selection`."""
    conn = open_display(None)
    window = create_window(conn, default_root(conn), 0, 0, 1, 1, 0, 0, 0)
    atom = intern(conn, selection.encode(), 0)
    set_owner(conn, atom, window, 0)
    if owner_of(conn, atom) != window:
        sys.exit(f"interact.py: can't own {selection}")
    return conn, window


def events(conn, seconds):
    """The connection's events for a while."""
    deadline, event = time.monotonic() + seconds, XEvent()
    while time.monotonic() < deadline:
        if not pending(conn):
            time.sleep(0.01)
            continue
        next_event(conn, c.byref(event))
        yield event


def answer(conn, request, offers):
    """Answers a selection request with the bytes `offers` has for its target; TARGETS lists them."""
    targets = intern(conn, b"TARGETS", 0)
    prop = request.property or request.target
    reply = XEvent()
    reply.notify = SelectionNotify(type=SELECTION_NOTIFY, send_event=1, display=conn, requestor=request.requestor,
                                   selection=request.selection, target=request.target, time=request.time)
    if request.target == targets:
        atoms = (L * (len(offers) + 1))(targets, *offers)
        change_property(conn, request.requestor, prop, intern(conn, b"ATOM", 0), 32, 0, atoms, len(atoms))
        reply.notify.property = prop
    elif request.target in offers:
        data = offers[request.target]
        change_property(conn, request.requestor, prop, request.target, 8, 0, data, len(data))
        reply.notify.property = prop
    send_event(conn, request.requestor, 0, 0, c.byref(reply))
    flush(conn)
    return request.target in offers


def own_clipboard(kind, path, seconds=300):
    """Holds the clipboard with the file's bytes as `kind` until another owner takes it (or for a while)."""
    conn, _ = owning("CLIPBOARD")
    offers = {intern(conn, kind.encode(), 0): open(path, "rb").read()}
    print("ready", flush=True)
    for event in events(conn, seconds):
        if event.type == SELECTION_REQUEST:
            answer(conn, event.request, offers)
        elif event.type == SELECTION_CLEAR:
            return


def drop_files(target, paths):
    """Drags the files onto the window where the pointer is, by XDND, and drops them."""
    conn, source = owning("XdndSelection")
    atom = lambda name: intern(conn, name.encode(), 0)  # noqa: E731
    uris = atom("text/uri-list")
    offers = {uris: "".join(f"file://{os.path.abspath(path)}\r\n" for path in paths).encode()}

    def message(kind, *data):
        event = XEvent()
        event.message = ClientMessage(type=CLIENT_MESSAGE, send_event=1, display=conn, window=target,
                                      message_type=atom(kind), format=32)
        for at, value in enumerate(data):
            event.message.data[at] = value
        send_event(conn, target, 0, 0, c.byref(event))
        flush(conn)

    message("XdndEnter", source, 5 << 24, uris)
    message("XdndPosition", source, 0, 0, 0, atom("XdndActionCopy"))
    if not any(event.type == SELECTION_REQUEST and answer(conn, event.request, offers)
               for event in events(conn, POLL_TIMEOUT)):
        raise AssertionError("the window didn't ask for the dragged files")
    message("XdndDrop", source, 0, 0)
    if not any(event.type == CLIENT_MESSAGE and event.message.message_type == atom("XdndFinished")
               for event in events(conn, POLL_TIMEOUT)):
        raise AssertionError("the window didn't take the drop")


XDG = os.environ.get("AR_UI_XDG", "")
LOG = os.environ.get("AR_UI_LOG", "")
ENV = {**os.environ, "XDG": XDG, "HUB": os.path.join(XDG, "data/agent-hub/hub.db"),
       "PROJECT": os.environ.get("AR_UI_PROJECT", "")}


def grab(window):
    """The window's pixels as (width, height, 8-bit RGB rows), as the X server has them now,
    once it shows something: under load the server can hand back a frame of one color (black)
    while the app presents, and the app never paints its window all one color."""
    deadline = time.monotonic() + stretched(POLL_TIMEOUT)
    while True:
        grabbed = grab_once(window)
        pixels = grabbed[2]
        if pixels[:3] * (len(pixels) // 3) != pixels or time.monotonic() >= deadline:
            return grabbed
        time.sleep(0.1)


def grab_once(window):
    """The window's pixels as the X server has them now."""
    data = subprocess.run(["timeout", "30", "import", "-window", hex(window), "-depth", "8", "ppm:-"],
                          check=True, capture_output=True).stdout
    # A binary PPM: P6, width, height, maxval, each after whitespace, then the pixels.
    fields, at = [], 0
    while len(fields) < 4:
        while data[at:at + 1].isspace():
            at += 1
        end = at
        while not data[end:end + 1].isspace():
            end += 1
        fields.append(data[at:end])
        at = end
    return int(fields[1]), int(fields[2]), data[at + 1:]


def cut(grabbed, x, y, width, height):
    """The rows of a region of a grab."""
    full, rows, pixels = grabbed
    width, height = min(width, full - x), min(height, rows - y)
    return b"".join(pixels[((y + row) * full + x) * 3:((y + row) * full + x + width) * 3] for row in range(height))


def settled_grab(window, region=None, seconds=POLL_TIMEOUT):
    """The window once two grabs a moment apart show the same (in `region`, if given), and
    whether they did before `seconds` were up; else the last grab. A caret stops blinking
    within seconds of the last key."""
    deadline = time.monotonic() + seconds
    def part(grabbed):
        return cut(grabbed, *region) if region else grabbed
    last = grab(window)
    while True:
        time.sleep(SETTLE_GAP)
        now = grab(window)
        if part(now) == part(last):
            return now, True
        if time.monotonic() >= deadline:
            return now, False
        last = now


def stretched(seconds):
    """`seconds`, longer in proportion when more is running than the machine has CPUs for
    (as when several suites run at once), up to four times: the app is slower then, not
    wrong. A condition that holds still passes as soon as it's seen."""
    try:
        busy = os.getloadavg()[0] / (os.cpu_count() or 1)
    except OSError:
        busy = 1
    return seconds * min(4.0, max(1.0, busy))


def eventually(check, seconds=POLL_TIMEOUT):
    """Retries `check` (which returns an error or None) until it passes or the time is up."""
    deadline = time.monotonic() + stretched(seconds)
    while True:
        error = check()
        remaining = deadline - time.monotonic()
        if error is None or remaining <= 0:
            return error
        time.sleep(min(POLL_INTERVAL, remaining))


def accessible_nodes(button_enabled=None):
    """Visible nodes with names, optionally restricted to buttons in the given state."""
    import pyatspi

    pid = int(os.environ["AR_UI_PID"])
    desktop = pyatspi.Registry.getDesktop(0)
    apps = [app for index in range(desktop.childCount)
            if (app := desktop.getChildAtIndex(index)) and app.get_process_id() == pid]
    if not apps:
        return None

    nodes = []
    pending = list(apps)
    while pending:
        node = pending.pop()
        if node is None:
            continue
        state = node.getState()
        matches_button = button_enabled is None or (
            node.getRole() == pyatspi.ROLE_PUSH_BUTTON
            and state.contains(pyatspi.STATE_ENABLED) == button_enabled
        )
        if matches_button and state.contains(pyatspi.STATE_SHOWING) and node.name:
            nodes.append(node)
        # A node can go away while we walk the tree. pyatspi reports -1
        # children for stale nodes, which range() treats as empty.
        pending.extend(node.getChildAtIndex(index) for index in range(node.childCount))
    return nodes


def accessible_labels(button_enabled=None):
    """Names of visible nodes, optionally restricted to buttons in the given state."""
    nodes = accessible_nodes(button_enabled)
    return None if nodes is None else [node.name for node in nodes]


def center_of(name, lowest=False):
    """The center of the one visible node named `name` (the lowest of them with
    `lowest`), in the window, or why there's none."""
    import pyatspi
    from gi.repository import GLib

    try:
        nodes = accessible_nodes()
        if nodes is None:
            return "the app's accessibility tree isn't available"
        named = [node.queryComponent().getExtents(pyatspi.WINDOW_COORDS) for node in nodes if node.name == name]
        if lowest and named:
            named = [max(named, key=lambda extents: extents[1])]
        if len(named) != 1:
            return f"{len(named)} visible nodes are named {name!r}"
        x, y, width, height = named[0]
    except GLib.Error as err:
        # Views can be replaced while traversing the accessibility tree.
        return str(err)
    if width <= 0 or height <= 0:
        return f"{name!r} has no size yet"
    return x + width // 2, y + height // 2


def query(sql):
    try:
        with sqlite3.connect(f"file:{ENV['HUB']}?mode=ro", uri=True, timeout=0) as db:
            row = db.execute(sql).fetchone()
        return "" if row is None or row[0] is None else str(row[0])
    except sqlite3.Error as err:
        return f"<{err}>"


def field(body, path):
    for part in path.split("."):
        if isinstance(body, list) and part.isdigit():
            body = body[int(part)] if int(part) < len(body) else None
        else:
            body = body.get(part) if isinstance(body, dict) else None
    return body if isinstance(body, str) else json.dumps(body)


def entities_matching(kind, wanted):
    """The entities of `kind` with every (path, value) of `wanted`."""
    try:
        with sqlite3.connect(f"file:{ENV['HUB']}?mode=ro", uri=True, timeout=0) as db:
            bodies = [json.loads(body) for (body,) in db.execute("SELECT body FROM entities WHERE kind = ?", (kind,))]
    except sqlite3.Error:
        return []
    return [body for body in bodies if all(field(body, path) == value for path, value in wanted)]


def expand(path):
    """A path with $PROJECT, $XDG and other variables filled in."""
    return os.path.expandvars(path.replace("$PROJECT", ENV["PROJECT"]).replace("$XDG", XDG))


def matching(pattern):
    pattern = expand(pattern)
    return glob.glob(pattern if os.path.isabs(pattern) else os.path.join(XDG, pattern), recursive=True)


def logged(text):
    """None if the app's output or its log files hold `text`, else why not."""
    for pattern in (LOG, os.path.join(XDG, "state/agent-hub/logs/*")):
        if pattern and holds(pattern, text) is None:
            return None
    return f"the app's log doesn't hold {text!r}"


def holds(pattern, text):
    for path in matching(pattern):
        try:
            if text in open(path, encoding="utf-8", errors="replace").read():
                return None
        except OSError:
            continue
    return f"no file matching {pattern} holds {text!r}"


def run(steps, window, out, name):
    set_focus(display, window, 2, 0)
    raise_window(display, window)
    settle()
    left, top = origin(window)

    def move(x, y):
        motion(display, -1, left + int(x), top + int(y), 0)
        settle(0.05)

    def press(number, times=1):
        for _ in range(times):
            button(display, number, 1, 0)
            button(display, number, 0, 0)
            settle(0.05)

    marked = {}
    source = os.environ.get("AR_UI_INPUT", steps)
    first_line = int(os.environ.get("AR_UI_FIRST_LINE", "1"))
    for number, line in enumerate(open(steps, encoding="utf-8"), first_line):
        original = line.strip()
        timeout = POLL_TIMEOUT
        if original.startswith("within "):
            try:
                _, limit, line = line.split(maxsplit=2)
                timeout = float(limit)
                if not 0 < timeout < float("inf"):
                    raise ValueError("expected a positive, finite timeout")
            except ValueError as err:
                sys.exit(f"{source}:{number}: {original}: {err}")
        verbatim = line.lstrip().startswith(("type ", "clipboard ", "sql ", "file ", "log ", "sh ", "entity ",
                                             "noentity ", "item ", "noitem ", "text ", "notext ", "textcount ",
                                             "textmatch ", "enabled ", "disabled "))
        line = line.rstrip("\n") if verbatim else line.split("#", 1)[0].rstrip()
        if not line.strip():
            continue
        verb, _, rest = line.strip().partition(" ")
        args = rest.split()
        try:
            if verb == "wait":
                settle(int(args[0]) / 1000)
            elif verb == "window":
                if error := eventually(
                    lambda: None if viewable(window) and painted(window) else "the window isn't ready", timeout
                ):
                    raise AssertionError(error)
            elif verb in ("text", "notext", "textcount", "textmatch", "enabled", "disabled"):
                from gi.repository import GLib
                import re

                count, label = rest.split(maxsplit=1) if verb == "textcount" else (None, rest)
                pattern = re.compile(label) if verb == "textmatch" else None
                button_enabled = verb == "enabled" if verb in ("enabled", "disabled") else None

                def check():
                    try:
                        names = accessible_labels(button_enabled)
                    except GLib.Error as err:
                        # Views can be replaced while traversing the accessibility tree.
                        return str(err)
                    if names is None:
                        return "the app's accessibility tree isn't available"
                    if count is not None:
                        found = names.count(label)
                        return None if found == int(count) else f"expected {count} of {label!r}, found {found}"
                    found = any(pattern.fullmatch(name) for name in names) if pattern else label in names
                    if found == (verb != "notext"):
                        return None
                    if button_enabled is not None:
                        return f"no {verb} button named {label!r}"
                    return f"{label!r} is {'still visible' if found else 'not visible'}"
                if error := eventually(check, timeout):
                    raise AssertionError(error)
            elif verb == "move":
                move(*args[:2])
            elif verb in ("click", "rclick", "dclick"):
                if len(args) != 2 or not all(arg.lstrip("-").isdigit() for arg in args):
                    # By name: the middle of the one visible node with it, once there is one.
                    found = []
                    last = rest.startswith("last ")
                    def check():
                        at = center_of(rest.removeprefix("last "), lowest=last)
                        if isinstance(at, str):
                            return at
                        found[:] = at
                        return None
                    if error := eventually(check, timeout):
                        raise AssertionError(error)
                    args = found
                move(*args[:2])
                press(3 if verb == "rclick" else 1, 2 if verb == "dclick" else 1)
            elif verb == "drag":
                move(*args[:2])
                button(display, 1, 1, 0)
                settle(0.1)
                # In steps, so the app sees a drag rather than a jump.
                (x1, y1, x2, y2) = map(int, args[:4])
                for step in range(1, 11):
                    move(x1 + (x2 - x1) * step / 10, y1 + (y2 - y1) * step / 10)
                button(display, 1, 0, 0)
            elif verb == "scroll":
                move(*args[:2])
                notches = int(args[2])
                press(5 if notches > 0 else 4, abs(notches))
            elif verb == "hscroll":
                move(*args[:2])
                notches = int(args[2])
                press(7 if notches > 0 else 6, abs(notches))
            elif verb == "key":
                for each in args:
                    chord(each)
            elif verb == "type":
                type_text(rest)
            elif verb == "shot":
                settle(0.3)
                path = f"{out}/{name}-{args[0]}.png"
                subprocess.run(["timeout", "30", "import", "-window", hex(window), path], check=True)
                print(path)
            elif verb == "clipboard":
                # The app answers a clipboard request on its own time: ask again for a while.
                deadline = time.time() + 2
                held = clipboard_text()
                while rest not in held and time.time() < deadline:
                    held = clipboard_text()
                if rest not in held:
                    raise AssertionError(f"the clipboard holds {held!r}")
            elif verb == "copy":
                kind, _, path = rest.partition(" ")
                holder = subprocess.Popen([sys.executable, __file__, "own-clipboard", kind,
                                           expand(path.strip())], stdout=subprocess.PIPE, text=True)
                if holder.stdout.readline().strip() != "ready":
                    raise AssertionError("couldn't take the clipboard")
            elif verb == "drop":
                move(*args[:2])
                drop_files(window, [expand(path) for path in args[2:]])
            elif verb == "mark":
                marked["window"], _ = settled_grab(window, seconds=timeout)
            elif verb == "settled":
                region = tuple(map(int, args[:4])) if args else None
                if not settled_grab(window, region, stretched(timeout))[1]:
                    raise AssertionError("the window kept changing")
            elif verb in ("changed", "unchanged", "restored"):
                x, y, width, height = map(int, args[:4])
                if "window" not in marked:
                    raise ValueError("no `mark` before")
                before = cut(marked["window"], x, y, width, height)
                def check():
                    differs = cut(grab(window), x, y, width, height) != before
                    if differs == (verb == "changed"):
                        return None
                    return "the region didn't change" if verb == "changed" else "the region changed"
                error = eventually(check, 0 if verb == "unchanged" else timeout)
                if error:
                    # The window as marked, to compare with NAME-failed.png.
                    full_width, full_height, pixels = marked["window"]
                    with open(f"{out}/{name}-marked.ppm", "wb") as image:
                        image.write(b"P6 %d %d 255\n" % (full_width, full_height) + pixels)
                    raise AssertionError(error)
            elif verb == "sql":
                sql, _, expected = rest.partition("=>")
                sql, expected = sql.strip(), expected.strip()
                def check():
                    actual = query(sql)
                    return None if actual == expected else f"got {actual!r}"
                error = eventually(check, timeout)
                if error:
                    raise AssertionError(error)
            elif verb in ("entity", "noentity"):
                words = shlex.split(rest)
                kind, wanted = words[0], [tuple(word.split("=", 1)) for word in words[1:]]
                if verb == "entity":
                    error = eventually(lambda: None if entities_matching(kind, wanted) else
                                       f"no {kind} has {dict(wanted)}", timeout)
                else:
                    error = eventually(lambda: f"a {kind} has {dict(wanted)}" if entities_matching(kind, wanted)
                                       else None, timeout)
                if error:
                    raise AssertionError(error)
            elif verb in ("item", "noitem"):
                sql = "SELECT count(*) FROM sequences WHERE kind = 'transcript_item' AND instr(body, ?) > 0"
                def found():
                    try:
                        with sqlite3.connect(f"file:{ENV['HUB']}?mode=ro", uri=True, timeout=0) as db:
                            return db.execute(sql, (rest,)).fetchone()[0] > 0
                    except sqlite3.Error:
                        return False
                if verb == "item":
                    error = eventually(lambda: None if found() else f"no item holds {rest!r}", timeout)
                else:
                    error = eventually(lambda: f"an item holds {rest!r}" if found() else None, timeout)
                if error:
                    raise AssertionError(error)
            elif verb == "file":
                pattern, _, text = rest.partition(" ")
                error = eventually(lambda: holds(pattern, text), timeout)
                if error:
                    raise AssertionError(error)
            elif verb == "nofile":
                found = matching(args[0])
                if found:
                    raise AssertionError(f"found {found}")
            elif verb == "log":
                error = eventually(lambda: logged(rest), timeout)
                if error:
                    raise AssertionError(error)
            elif verb == "nolog":
                if logged(rest) is None:
                    raise AssertionError(f"the log has {rest!r}")
            elif verb == "sh":
                done = subprocess.run(["bash", "-c", rest], env=ENV, capture_output=True, text=True)
                if done.returncode:
                    raise AssertionError(f"status {done.returncode}: {done.stderr.strip() or done.stdout.strip()}")
            else:
                raise ValueError(f"unknown step {verb!r}")
            settle()
        except Exception as err:  # noqa: BLE001 - every failure stops the run the same way
            write_names(f"{out}/{name}-failed.txt")
            sys.exit(f"{source}:{number}: {original}: {err}")


def write_names(path):
    """The accessible names showing when a step failed, one a line, for telling why."""
    if not os.environ.get("AT_SPI_BUS_ADDRESS"):
        # This run has no accessibility bus (its steps check no text): AT-SPI would abort.
        return
    try:
        names = accessible_labels()
    except Exception:  # noqa: BLE001 - a diagnostic only
        return
    if names is not None:
        with open(path, "w", encoding="utf-8") as listing:
            listing.writelines(f"{name}\n" for name in names)


if __name__ == "__main__":
    if sys.argv[1:2] == ["shown"]:
        # Whether a window shows on the display now (no waiting).
        sys.exit(0 if any(viewable(window) for window in children(root)) else 1)
    if sys.argv[1:2] == ["window"]:
        found = find_window(float(sys.argv[2]) if len(sys.argv) > 2 else POLL_TIMEOUT)
        if not found:
            sys.exit("interact.py: no window showed")
        print(hex(found))
    elif sys.argv[1:2] == ["own-clipboard"] and len(sys.argv) == 4:
        own_clipboard(sys.argv[2], sys.argv[3])
    elif sys.argv[1:2] == ["run"] and len(sys.argv) == 6:
        run(sys.argv[2], int(sys.argv[3], 16), sys.argv[4], sys.argv[5])
    else:
        sys.exit(__doc__)
