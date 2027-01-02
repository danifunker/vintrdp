# Changelog

What's new in each release of vintrdp. Every push to `main` publishes a build
as the latest release (`1.0.<run>`); its page on GitHub also lists the commits
since the one before. Releases before 1.0.34 are described only there.

## Unreleased

- The screen's updates reach the window at most 30 times a second (`-F FPS`,
  `-F 0` for no limit), for every protocol and front end: a busy server
  changed the screen hundreds of times a second, and the window drew each
  one, which no display shows and which costs power. The last change is
  always shown.
- `-v`: RDP counts messages (PDUs), not "frames", since one change to the
  screen is often many; and every session reports how often the screen
  changed and how often the window was told.

## 1.0.39 (2 January 2027)

- Windows: the window is drawn from a copy of the screen, so the session
  goes on taking the server's updates while it draws. Drawing used to hold
  the screen while it scaled, and the updates waited in the network's
  buffers: the lag grew to seconds when drawing was slow (scaled up, above
  all with Smooth scaling). Each paint now shows the newest screen.
- Smooth scaling spreads its work over the computer's cores.
- `-v` reports for RDP too: the server's frames a second, bandwidth, how busy
  decoding is and how long frames wait for it; and on Windows how often and
  how fast the window is drawn.
- Windows: the icon has 20, 24 and 40 pixel images, and the title bar takes
  the one for the window's DPI, rather than a scaled 16 or 32.

## 1.0.38 (1 January 2027)

- **Smooth scaling** (off by default): scaled up, the session blends between
  pixels instead of repeating them. In the connection's settings, the window's
  menu (on a Mac, **Session**), the status bar, and `-S smooth`. On Windows
  vintrdp scales it itself (bilinear), which GDI can't.
- Windows: while key combinations go to the remote, every key does, so
  Shift+Alt+Tab no longer also switches this computer's keyboard language.
- Windows: while they stay here, Alt+Space opens vintrdp's window menu and
  Alt+F4 closes its window, as in any window; they used to go to the remote.
- VNC and other servers that set their own size: the window behind full
  screen and a `-G` window now leave room for the status bar, so they show
  the session without black bars at the sides. `-G WxH` is the session's
  size everywhere, with the status bar under it.
- Windows: the title bar's icon shows after starting in full screen and
  leaving it.
- `vintrdp -h` lists the session's keys: Ctrl+Alt+End, Ctrl+Alt+Home,
  Ctrl+Alt+Break.

## 1.0.37 (1 January 2027)

### The session window

- **Scale to window** is a setting of each connection (a checkbox under the
  size in the connection manager) and `-S on|off` on the command line. It's
  on by default. Off, the session is shown pixel for pixel: with scroll bars
  on Windows; on macOS and Linux a window too small for it still shows all of
  it, smaller.
- Scaling applies in full screen too: a session smaller than the screen is
  scaled up to it, keeping its shape.
- `-G WxH[+X+Y]` gives the window a size and a place, as X programs'
  `-geometry` does (`-X`, `-Y` from the right and bottom edges). GTK can't
  place a window, so there it sets the size only.
- A session too big for the screen gets a smaller window in its own shape, so
  it shows without black bars. On Windows this includes the window behind
  full screen: leaving a session started with `-f` no longer gives a
  1024x768 window with bars.
- A status bar under the session, in a window: **Send Ctrl+Alt+Del**,
  **Send key combinations to remote**, **Scale to window** and **Full
  screen**. It's hidden in full screen.
- Windows: the session and manager windows show the application icon in the
  title bar, which opens the window's menu.
- Windows: the pointer no longer disappears over the title bar and its menu
  when the server changes its cursor. With `-M`, the server hiding its pointer
  hides nothing.

### Keyboard

- Key combinations your own computer keeps (Alt+Tab, the Windows key and its
  combinations, Alt+Esc, Ctrl+Esc; on a Mac ⌘Tab, ⌘Space and Ctrl+arrows) go
  to the server in full screen, and in a window too with **Send key
  combinations to remote**: in the window's menu (on a Mac, the new
  **Session** menu), in the status bar, or with Ctrl+Alt+Home. The window's
  title says so while it's on. On a Mac this needs vintrdp allowed under
  Privacy & Security ▸ Accessibility; macOS asks the first time.
- Ctrl+Alt+End sends Ctrl+Alt+Del, as in Microsoft's client; so do **Send
  Ctrl+Alt+Del** in the menu and the status bar.

### VNC

- Clipboard text in any script with TightVNC 2.8.53 and later, both ways, in
  TightVNC's own UTF-8 messages; other servers keep Latin-1. vintrdp now logs
  in by Tight's security type when a server offers it, which is what lets
  TightVNC offer it. Tested with TightVNC 2.8.91 on Server 2003: Greek,
  Korean, Hebrew and Arabic.

### X11

- A built-in window manager for `x11://` displays: programs that come with
  none get title bars with a close box, moving, resizing, click to raise and
  focus, and cascaded placement, instead of piling up undecorated in the top
  left corner. Another window manager (twm, fvwm, a desktop's) takes over from
  it when it starts, and it takes the windows back when that one quits.
  `?wm=off` turns it off; `xdmcp://` sessions bring their own and get none.
- Fixed: windows a window manager had framed stayed hidden when it
  disconnected.

## 1.0.36 (31 December 2026)

- While the connection manager detects, and while a connection is on its
  way, a small window says what's happening and blocks the rest, with
  **Cancel**: a sheet on macOS, the same on Windows and Linux. Detection runs
  in the background, so the app no longer stalls for its three seconds.
- Windows XP's refusal of an address after a couple of connections that never
  logged on (TermService event 1006, "large number of incomplete
  connections"): vintrdp asks a host about RDP at most once a minute, a probe
  XP resets counts as RDP (busy) and isn't repeated, and a connection XP
  refuses is tried again every 30 seconds, up to three times, with "Server
  busy, trying again in 30 seconds". When it still refuses, the error says
  why.

## 1.0.34 (31 December 2026)

- Windows: the session is scaled to the window, down as well as up, keeping
  its shape (HALFTONE when shrinking, so thin strokes survive). **Scale to
  window** on the window's menu switches it off for 1:1 with scroll bars.
  ([#17](https://github.com/danifunker/vintrdp/issues/17))
- Clipboard: the server's format list is acknowledged before its data is
  asked for, as the protocol has it.
- Windows XP on ARM64 (PiXP): builds with TLS, in every release.
