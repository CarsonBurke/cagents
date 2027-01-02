# Embedded browser panes (CEF)

Browser panes run on Chromium, embedded through CEF (issue #5557). In
development, `mise run dev:browser` builds the CEF browser host beside the UI.

CEF works on Linux only so far. CEF panes render pages, resize, follow
navigation and history, and report their address, title and loading state.
They take the pointer, the wheel, touch, the keyboard and input methods,
show the page's pointer shape, and open a page's own drop-down lists over
it. Text copied, cut or pasted in a page goes to and from the system
clipboard, and a page's file input opens the system's file dialog.

A pane that hibernates, or that cagents reopens after a restart, comes
back on the page it showed, scrolled where it was left, with its back and
forward history. What was typed in the page isn't part of that, so a page the
person has typed or pasted into stays open instead, until another document
replaces it: a link, a reload or a form the page submits by loading its answer.
An anchor, a route the page's own script changes to, a frame inside the page
and a form sent by script leave it open, since the UI can't tell whether the
text is still wanted. Only keys that change the text of a focused field count,
so shortcuts, Enter, keys that scroll the page and the address bar don't. At
most four pages stay open off screen for this alone, beyond the panes the
window keeps live; past that, the one typed in longest ago hibernates and its
text is lost. Closing the pane, a restart or a crash loses it too.

A window a page opens gets a pane of its own, beside the page's, and the two
stay connected as in any browser: a sign-in's popup reaches the page that opened
it through `window.opener`, and closing itself closes its pane and gives the
keyboard back to the page. A page opens one only by a press or key in it, which
counts for a few seconds; one it tries to open by itself is refused, and the
page told so, as by any browser's popup blocker. A page that opens one after the
person has gone on to another pane or channel leaves them there; the window
waits beside its page. While a page and a popup window it opened are both open,
neither hibernates, which would part them, and the page stays another 30 seconds
once the window closes, to finish what the window told it. Pages opened as tabs
hibernate as usual. A restart, or a switch to drawing in software after a GPU
failure, reopens each page on its own. An agent's page opens its windows through
the daemon, as separate pages of the agent's. Only text reaches the clipboard: a
page that copies an image is refused, and a page that reads the clipboard with
`navigator.clipboard.read` or `readText` reads its text only, and only once the
person allows it each time. A paste is plain text, and it reaches the page as an
event the page's scripts could have made, so a page that ignores those sees
nothing pasted.

## How it works

The UI never links Chromium. `cagents-browser`, an executable beside
`cagents-ui`, is the CEF browser host. The first window to open a CEF pane
starts it, and each talks to it over a `SOCK_SEQPACKET` socket; the protocol is in
`crates/cagents-browser/src/protocol.rs`. The same executable runs each of
Chromium's subprocesses.

- The host renders every pane offscreen with GPU shared textures. For each
  frame, it copies the changed regions on the compositor's GPU with Vulkan
  into a pool of three DMA-BUFs it shares with the UI, then tells the UI
  which buffer to show.
- Where that GPU path is unavailable, Chromium draws each frame in
  software instead, and the host copies the changed regions into a pool of
  three buffers in shared memory, sealed memfds the UI's compositor maps
  through `wl_shm`. The host chooses this for every pane when the desktop
  imports no DMA-BUFs, no Vulkan device matches the compositor's, or that
  device writes no layout the compositor imports.
- Otherwise the host checks the whole GPU path once, before any pane
  opens. A hidden 64-pixel browser loads a blank page with shared
  textures, the host copies its first GPU frame into a DMA-BUF as it would
  a pane's, and the UI asks the compositor to import that buffer
  (`Event::FrameCheck`, answered by `Request::FrameChecked`). Pane
  requests wait meanwhile (cookie imports do not), so every pane opens
  with the frames that work and none reloads. The host chooses software
  frames when Chromium paints the blank page in software, draws no GPU
  frame within two seconds of it loading (as in a nested session on
  Wayland, where Chromium can't allocate the buffers it shares; issue
  #7844), the copy fails, or the compositor refuses it. The check takes
  as long as Chromium's first frame where the GPU path works, and at most
  eight seconds.
- Failures after the check remain possible but rare. A pane opened on the
  GPU path is reopened at its address with software frames, as every pane
  opened after it is, when the desktop refuses its buffers, the host can't
  copy its frames, or no frame arrives from Chromium's GPU process within
  three seconds of its page loading, or ten of its document appearing,
  before any pane has had one. The reopened pane keeps its address but not
  its back and forward history, which CEF can't restore into a new
  browser. While a visible pane has not yet presented its first frame—
  including during the startup check, after load completes without a
  paint, and across a software-frame reopen—the UI keeps the pane's normal
  loading indicator up so the pane never sits blank and idle, and a reopen
  reads as one load. A new host checks afresh. When Chromium itself paints
  a GPU pane in software, as it does with its GPU compositing off, the
  pane goes on in shared memory without reopening. Setting
  `CAGENTS_BROWSER_FRAMES=software` forces software frames, without the
  check, for tests and native evidence of that path. Once the host
  decides whether frames are drawn on the GPU or in software (and if
  Chromium or a pane later falls back to software), it reports the active
  mode and reason (`Event::Ready.frames` / `Event::FrameMode`), which
  Settings → About displays as **Browser frames**.
- In the UI, one client thread serves every CEF pane. It imports the
  buffers through `zwp_linux_dmabuf_v1` on a Wayland queue of its own and
  attaches them to the pane's child surface, placed and clipped through
  `wp_viewport`. It returns each buffer to the host when the compositor
  releases it.
- That thread never waits on the host. It polls the host's socket, the
  compositor's connection and a wake the panes' mailboxes signal, and it
  queues requests while the socket is full. A stalled host stalls its panes'
  frames only.
- Pool sizes are rounded up to 128 pixels, so resizing a pane doesn't
  reallocate its buffers each time. A hidden pane gives its pool up.
- Chromium's own fractional-scale handling is off: the host takes each
  pane's scale from the UI, and the viewport maps physical pixels to the
  pane.
- Pages run in Chromium's sandbox: renderers in user, PID and network
  namespaces of their own under seccomp-bpf, so a page that exploits a
  flaw in Chromium is held in its renderer. cagents ships no setuid
  `chrome-sandbox`, so the sandbox needs unprivileged user namespaces.
  Before CEF starts, the host forks a child that tries what Chromium's
  sandbox will: a user namespace it maps itself into, PID and network
  namespaces inside it, and a nested user namespace without capabilities.
  An AppArmor profile applies to the host's executable, so the child is
  held to the same policy as Chromium's zygote. Where that fails, as under
  Ubuntu 24.04's `kernel.apparmor_restrict_unprivileged_userns` without the
  .deb's AppArmor profile, with `kernel.unprivileged_userns_clone` or
  `user.max_user_namespaces` at 0, in a container or Flatpak, or as root,
  the host runs its pages unsandboxed rather than refuse them, and says why
  in its greeting. The UI then shows a warning, once per reason and again
  if the sandbox ran in between, saying how to turn it on. Where only the
  .deb's profile is missing, a copy the AppImage or `install.sh` installed
  has to be removed first, because its menu entry hides the package's, so
  the warning gives that copy's uninstall command. The profile's
  `cagents-profile.json` remembers it. Setting
  `CAGENTS_BROWSER_SANDBOX=off` turns the pane host's sandbox off, for tests
  and native evidence of that notice.
- Each cagents instance has its own CEF profile, `browser-cef` in its data
  directory. Chromium runs one process per profile, so the instance's windows
  share one host, whichever of them started it. A window connects to
  `host.sock` in the profile, and starts a host when none listens there. The
  host holds `host.lock` from before CEF starts until its process is gone. One
  started while another has the lock sends its window to that one
  (`Event::Shared`), or waits for it to end. A window whose host ends before
  answering it starts over with what it asked for. After five attempts,
  not counting real waits for another version's window, its panes say why no
  browser served them (`BrowserEvent::Unreached`).
- The host takes a connection only from this user's processes, by the
  kernel's word for the peer, and none from an agent's session. A window
  checks the host it finds the same way. This can't tell cagents from another
  program the person runs. An instance an agent runs admits its own kind, and
  the person's windows don't use its host. A window opened from the tray first
  waits for its launcher, the daemon's child, to exit. Each window numbers its own panes, and the host
  translates: a request reaches only panes of the window that sent it, and an
  event only the window its pane is in.
- A tab open in several windows has a page of its own in each. Going somewhere in
  one leaves the others' pages, and what was typed in them, where they are
  (`BrowserRuntime::kept`). The tab's saved session is where a window last went
  with it, and where a window that opens it later starts, or whose own page has
  hibernated (`BrowserHandle::follow_page`).
- The host ends when the last window closes its socket, and kills its own
  process group if that takes ten seconds, or if its message loop is stuck and
  doesn't notice. A window gives a host that doesn't answer thirty seconds: it
  sends `Request::Ping` two seconds after a request, and once no answer comes its
  panes say so and it lets go. A host that the window started itself gets ninety
  seconds for its first answer, since an earlier one may still be closing and the
  disk may be slow. A message loop that hasn't noticed a window
  leaving after twenty seconds hangs for the others too, so the host tells every
  window that it stopped responding and ends, and **Try again** starts another. Time
  the computer slept doesn't count, and time the host was itself stopped counts
  as one second at most (`patience.rs`).
  The first window's compositor decides how frames are drawn, and a window on another compositor has its
  own drawn in software.
- An agent's page runs in one window at a time, for every window opens the pages
  agents are at work in, shown or not. The first to open it has it, and the
  others' panes wait for it (`Event::Elsewhere`), at the address it goes to
  (`BrowserHandle::follow_page`). It moves as it is, with its
  DevTools target, once its own window doesn't have it on screen and another
  does, when the person asks for it there (`Request::Take`), or when its window
  lets go of it. A PDF or anything else its window draws over it doesn't move it.
  What an agent's page is saving goes on. One that crashed opens anew, and one
  that closed itself doesn't. A window that can show only software frames opens
  its own if the page's are drawn on the GPU.
- Windows and hosts of different versions run side by side during an update
  and share nothing. The host answers such a window with its own version and
  serves it nothing. A host started beside a 0.2.23 or older one, which doesn't
  listen, finds the profile in use (`Event::ProfileInUse`). Either way the
  window's panes say that another version has the browser, and open once it
  has let go. Raise `PROTOCOL_VERSION` with every update of CEF too, so that
  windows of the new version don't stay on the old engine.
- Chromium encrypts the profile's cookies with a key it keeps in the
  desktop keyring when the host names one (#7813). Before CEF starts, the
  host asks the session bus, within two seconds and without asking anything
  that prompts, which keyrings Chromium could use: the Secret Service if its
  `default` alias names a collection, locked or not, and on KDE KWallet 6
  or 5 if its network wallet exists. Unlocking a locked keyring is the
  desktop's usual prompt. Chromium waits for it off its main thread, so the host
  isn't taken to hang (`tests/locked_keyring.rs`). Chromium's own detection isn't used: with a
  Secret Service that has no default collection, it asks for a password for
  a new keyring and holds every cookie until it is answered.
- A new profile takes KWallet on KDE and the Secret Service elsewhere, or
  `basic`, Chromium's built-in key, which anyone who can read the profile
  can use. The choice is pinned in the profile's `cagents-profile.json`.
  Every store reads cookies written under `basic`, so a profile on `basic`
  moves to a keyring once there is one. A keyring's key reads only its own
  cookies, so a profile never moves from its keyring to another. While its
  keyring can't be used, or would prompt for more than unlocking, a launch
  uses `basic`, can't read the cookies stored under the keyring and keeps
  the pin, so that those Chromium kept may be read again once the keyring
  is back. A bus that doesn't answer in time changes nothing. The probe
  asks only about a pinned keyring, or else about the keyrings in the order
  above up to the first usable one, so it starts no daemon it wouldn't use.
  The snapshot host keeps `basic`: its profile is in memory and never
  signed in.
- Sign-ins imported from another browser (see
  [Importing browser logins](browser-import.md)) are set in the person's
  global request context, never an agent's profile, and persist like any
  cookie the profile stores, session cookies included: panes are restored
  across launches, so the host keeps session cookies. The UI sends them in
  a sealed memfd attached to the request. The host sets them a chunk at a
  time, writes them to disk, and reports how many Chromium accepted and
  skipped. The profile's state records when the person was offered the
  import: the host asks the UI to offer it once for a new profile, and
  again each time a launch can't use the pinned keyring.
- When the host exits, every open CEF pane shows that the browser stopped,
  and why when the host can tell: it couldn't start, its CEF runtime is
  missing, or it speaks another version's protocol. The next pane to open
  starts a new host.
- A pane whose software frames can't be shown, because the host can't
  allocate or fill their buffers, stops with that reason rather than
  staying blank.
- The host turns each key into what Chromium expects on Linux: the DOM key
  and code, the Windows key code pages still read, and the text it types.
  Key codes follow the US layout for the key's position, as Chromium's own
  Linux port does when a layout has no Latin letter on the key.
- Chromium's own clipboard can't reach the system's: the host has no
  window for the compositor to give one to. So before a frame's own
  scripts run, the host's renderer adds one that keeps a native function,
  and every built-in it uses later, to itself.
  - A copy or cut is read while the page's listeners run and sent once
    they finish: the page's own text if it cancelled the event, or else
    the selection. A selection in a password field is never sent.
  - `navigator.clipboard.writeText` and `write` work from a focused
    document that the permissions policy lets write. The host itself
    takes text only from the focused frame of a pane that has focus, or
    that was clicked or typed in during the last second, so a page in the
    background can't write the clipboard however it tampers with its own
    scripts. The permissions policy check runs in the page's renderer, so
    it holds against the page's scripts but not a compromised renderer.
  - `navigator.clipboard.readText` and `read` ask the person first. The
    script refuses a read unless its document has focus, the permissions
    policy lets it read and the person has just clicked or typed in it
    (`navigator.userActivation.isActive`). The host then refuses it unless
    it comes from the focused frame of the person's own pane, not an
    agent's, which has focus or was clicked in during the last second,
    and the person pressed a button or key in that pane within the last
    five seconds; a frame with no web origin, such as `about:blank`, is
    refused too, and so is a second read while one waits. Under the
    pane's toolbar, the window then asks whether the frame's origin, and
    the page's own when the frame is embedded from another, may read the
    clipboard. Allow takes presses only half a second after the question
    appears, so a click meant for the page can't land on it. The page
    gets the system clipboard's text, `read` as one `text/plain` item, if
    the person allows it, and a `NotAllowedError` if they don't, if a new
    document arrives, or if the frame has moved to another origin or an
    agent has taken the pane by the time they answer. Nothing is
    remembered: each read asks again. Chromium's own clipboard
    permission, which a page reaches by calling the clipboard's original
    methods around the script and which would read Chromium's clipboard
    rather than the system's, is always refused.
  - A paste reads the system clipboard only after a paste key. The script
    stops Chromium's paste event, asks the UI for the system clipboard's
    text, and pastes that with a paste event and `insertText`. Input after
    the paste key, typing and clicks alike, waits for the paste, up to
    250 ms for it to start and a second more for it to finish, so it lands
    after the pasted text. Input after a middle click waits the same way,
    until the script says that the click pastes nothing.
  - What the person selects in a page becomes the desktop's primary
    selection once they let go of the button or of Shift, unless it is in a
    password field, and their middle click in a field pastes it, the way a paste
    key pastes the clipboard. Chromium's own selection buffer would be the
    whole browser's, so the script stops that paste and asks the UI for the
    primary selection's text instead. A middle click pastes nothing in a
    frame that runs no script: offscreen panes never write a selection to
    the buffer, and the host has no window that could get the desktop's.
    What an agent selects stays in the page, as does what a page selects
    more than a second after the person's last key or left click in it;
    Chromium doesn't say who made a selection. An agent's middle click
    pastes nothing.
  - A drag stays in the pane it started in. A site's drag-and-drop, such
    as a sortable list built on `draggable`, works, and so does dragging
    selected text into a field of the same page. A drag carries Chromium's
    own drag data, not the system clipboard's, so the host plays it back
    into that pane's browser alone: over the pane, the page hears it move
    and drop; off the pane, over another pane or anything else in the
    window, it is over nothing, and a release there drops nothing. The
    host takes a drag only while the person's button is down in the pane,
    so one a page or an agent starts without a press is refused, and
    Escape, hiding the pane or its losing focus cancels a drag under way.
    Files are all that can be dropped into a pane from outside it, and only
    into the person's own. While they are over the pane, the page hears that
    a file is, so it can show where it takes one; on the drop the UI hands
    the host their paths, the files enter the page anew, with their kinds,
    which lets its renderer read them, and drop a few frames later, as a page
    may show where it takes files only once it hears of some. The page gets
    their contents as in any browser, unless it was hidden, left or asked
    something meanwhile. Dropped where the page takes none, they don't open in its
    place, as Chromium would have them do. An agent's page takes none, even
    while the person controls it; its file dialog still opens. The pointer shows
    whether a drop would land, but no image of what is dragged follows it.
  - Chromium's PDF viewer shows a PDF in the person's pane, and its text
    can be selected and copied. It runs no clipboard script, and its
    plugin draws the text, so no frame's script can read what is
    selected. Chromium reports the selection to the host, which puts it
    on the system clipboard on a copy key, as it does any other frame's
    copy; Cut copies, since nothing there is edited. An agent's pane
    doesn't open the viewer, an extension page, because its pages load
    only web addresses. When the server sent an agent's main frame a
    PDF and Chromium opens its viewer for it, the host tells the UI,
    which reserves a private cache path and asks the host to fetch the
    PDF through `CefURLRequest` in that agent pane's own request context,
    forwarding the navigation request's `User-Agent` header. That carries
    the agent profile's cookies and redirects, enforces the preview size
    limit, and checks that the bytes are a PDF before opening it in the
    app's own viewer. A reload that loads puts that away and fetches again. A PDF inside a frame of an agent's page stays blank,
    and the agent itself, through DevTools, sees the viewer's empty page.
  - Clipboard text longer than 8 KB travels in a memfd, up to 32 MB.
- CEF can't be given a browser's session history, so a reopened pane's
  browser starts on its current page alone. The UI keeps the pane's
  history: the browser's own entries, framed by the saved ones it doesn't
  hold. Back or Forward onto one of those loads it as a new page; within
  the browser's entries they are its own Back and Forward. A page typed or
  stepped to while another loads replaces that load at once, as in
  Chromium, and Back while a typed page loads stops it.
- Before a main frame's own scripts run, its renderer adds one more that
  reports where the page is scrolled, once scrolling pauses for 300 ms or
  at least each second while it goes on. A reopened pane's first page is
  scrolled back to the saved offset once it commits, and again each time
  it grows, until it gets there, the person scrolls, clicks or types, or
  three seconds pass after its load event. A history list cut to fit a
  message says how many entries were left out before it, so the browser's
  Back and Forward still line up with the UI's history.
- Each frame's renderer tells the host which element it focused. The
  input method is on while an editable field in the focused frame has
  focus, however it got it, and off otherwise; a password field asks the
  input method for no composition. Until an input method composes, its
  window opens where the field was clicked, or else at the field's start.
- A touchscreen reaches the page as touch, not as a mouse: each finger
  the pane takes goes to Chromium from its press to its lift, and
  Chromium makes taps and scrolls of them, as it does on a touchscreen of
  its own. A tap focuses the pane as a click does, and a finger's press
  counts as a click does for the clipboard and the input method.
  Chromium follows up to 16 fingers; more are left out. When the pane
  loses focus or is hidden, the host cancels the fingers still on it,
  since their lifts go elsewhere, and a press of a finger the host still
  holds cancels the old one first. Selecting text by touch shows no
  handles to drag, and a drag a finger starts is refused, as is any drag
  no button press began.
- Chromium opens a page's file dialog itself, through the desktop's file
  chooser portal.
- A page's `alert`, `confirm`, `prompt` and `beforeunload` dialogs wait for
  the person under the pane's toolbar, named by the origin that asks and, for
  an embedded page, the one around it. Only then does the page go on, and it
  takes no presses or typing meanwhile. The page chooses when a dialog
  appears, so accepting takes no press for the first half second it is in
  view with nothing over it, and no key answers it until one of its controls
  has also had the keyboard for as long, nor for half a second after the
  person last typed what they were typing then.
  One dialog shows at a time, and another frame's waits for it, except that
  the question before leaving goes first. A dialog goes when its page does,
  when the pane is told to go elsewhere, after which the page asks nothing
  more, and with a pane that hibernates. An agent answers the dialogs of a
  pane it drives over DevTools; while it isn't connected they are dismissed.
- The person can open an `https` server on this computer though its
  certificate can't be verified, as a development server's own can't. The
  same dialog asks, and names the device where the address leads to one. Only
  `localhost`, names under it and loopback addresses are asked about: a public
  name is refused, even one that resolves to loopback, as is a revoked or
  broken certificate. An answer is for one name, one port and one certificate,
  and lasts as long as the window; a changed certificate is asked about again.
  The toolbar says **Not verified** while such a page shows. An agent's pane
  neither asks nor uses the person's answers. Chromium would have an agent's
  profile inherit them, so each is given a refusal of its own for every name
  the person accepts, before Chromium has their answer.
  Chromium records an exception for a name and a certificate on every port,
  and in the profile, so the host keeps the list that decides. It clears
  Chromium's when it starts and ends, and before a page opens on another port,
  and refuses what a page loads from a port that wasn't allowed. It can't see
  WebSockets: those reach another port of the same name if it has the very
  certificate the person accepted. A service worker's own requests to such a
  server are refused by Chromium, whatever the person answered. A page can
  still open unasked over a connection that was already there, and has then run
  its scripts. The host notices, marks it, and loads it again to ask, for which
  it closes every connection of the person's profile, other panes' too.
  Chromium's record holds one certificate for each name, so of two servers with
  the same name and different certificates only the one opened last stands. The
  other's page can load nothing more. A row under its toolbar says so and offers
  to reload, over new connections, which asks about its certificate again. Until
  then the page keeps the keyboard and goes on with what it has. Going to
  another server can also clear Chromium's record of every name. The pages that
  had one then say the same, but open again without asking. Neither page can
  load from the other's server, and a page isn't told of a server it only loads
  parts from. With names of their own, such as `app.localhost` and
  `api.localhost`, two servers' certificates can stand at once.
- A server that asks for a name and a password by HTTP's own means (Basic or
  Digest) is refused at first, whatever asked, as CEF doesn't tell a page from
  an image at the same address. When the page the person opened is what came
  back refused (401), the same dialog asks them over it. It names the origin and
  says when the answer isn't encrypted, and leaves out the server's own words.
  Signed in, the page loads again and gets the answer; cancelled, the refusal
  stays. So images, frames, a page's requests, proxies and agents' panes never
  ask, and neither does a page that a form was sent to, which would be sent
  again. What they typed is in no log or saved state. Chromium keeps it in
  memory until the pane shows another origin or closes, its page's process
  ends, loading the page fails or becomes a download, or a question is
  cancelled or its answer refused, and gives it to
  whatever loads from that origin meanwhile, in another pane too, as any
  browser does. It can forget only everything at once, so another pane signed
  in the same way is then asked again when it next opens a page.
- Chromium downloads a file in the person's pane itself, so the page's
  cookies, redirects and form posts apply. The host tells the UI the file's
  suggested name and size, then waits. The UI makes a private directory in
  the browser cache for the file and tells the host to write the file
  there; nothing is written until then. The host reports progress at most
  every 250 ms, and the UI keeps only a download's latest progress when its
  event queue is full, never dropping a download's start or end. When the
  download finishes, the UI checks that the file is the one it named, at the
  size reported, and moves it into the Downloads folder. A strip under the
  page lists the pane's downloads, newest first, keeping the last eight that
  ended and any whose file couldn't be moved there. A running download offers
  Cancel; a saved one offers Open and Show in file manager; a failed one offers Try again, which downloads its address
  again in the same pane.
  - A page's first download goes ahead, and so does one after the person
    presses a key or button in the pane, or one at the very address they
    opened. After the first, one that address redirects to, or a page
    starts by itself, waits, nothing written, until the person allows or
    blocks it, as Chrome asks. The host decides this itself rather than
    rely on Chrome's download limiter, which belongs to Chrome's own
    browser windows, not to the Alloy-style windowless browsers the panes
    use.
  - An interrupted download stays in the host, since Chromium resumes one
    interrupted for a transient reason by itself. Its row says why it
    stopped and offers Resume until it goes on or is cancelled.
  - A pane runs at most 16 downloads at once; the host refuses any more,
    and the UI says which file wasn't downloaded.
  - A pane hibernates only once its downloads end. Closing a pane, its page
    closing itself, its host stopping and the pane reopening without GPU
    acceleration each stop its downloads and remove their partial files;
    each row says which.
  - An agent's pane saves its downloads into Downloads/cagents as before.
- A page's drop-down list paints into an image of its own. The host keeps
  it and copies it over the page in each frame, so it shows inside the
  pane's surface.
- One message carries at most 64 KB. Addresses the host reports are cut to
  16 KB, titles to 2 KB, and a history list to 40 KB around its current
  entry, so a page with a megabyte-long address can't break the
  connection. The UI sends an address longer than 16 KB in a sealed memfd
  attached to the message, up to 2 MB, so a long saved address still
  opens. For any other page at so long an address, the pane shows and saves
  the address of its site alone, or `about:blank` when the part reported
  doesn't tell the site.

The approved plan had CEF initialize on a thread of the UI process. It
runs in a separate host process instead. That way the UI's lanes never link
Chromium's 300 MB runtime, and Chromium's crashes, memory and graphics
stack stay out of the UI's process.

## Page snapshots

The same executable draws the snapshots of the pages agents show in a
conversation (#7398) when started with `CAGENTS_BROWSER_ROLE=snapshots`. The
UI starts one such host, at a lower priority, with the first page that needs
drawing, whichever engine its panes use, and stops it after a minute with
nothing to draw. It draws one page at a time and hosts no panes.

The page is an agent's, so the host holds it in on every side it can:

- Chromium's sandbox is on, and the GPU is off. Where the sandbox can't
  run, the snapshot host doesn't start, and nothing can turn it off.
- The profile is in memory under a fresh directory, with no DevTools pipe.
  Network requests go to a proxy that isn't there, and WebRTC may use no
  other route.
- The page arrives in a sealed memfd and is served from a scheme of its own,
  `cagents-page`, registered only in this role, with a
  `Content-Security-Policy` of `default-src 'none'` that allows only inline
  script and style, and `data:` and `blob:` images, fonts and media. Its
  `sandbox allow-scripts` directive gives the page an opaque origin and takes
  away forms, popups, dialogs and navigation.
- In the browser process, the host refuses every navigation but the page's
  own, every request but the page, popups, dialogs, file choosers and
  permissions.

The host lays the page out at the asked width in the asked color scheme, with
reduced motion, waits a moment after it loads, measures the document's
height and captures that much, up to the asked height, as a PNG. A page that
takes more than 10 seconds is given up on. `crates/cagents-browser/src/snapshot.rs`
holds the policy; `tests/snapshot_host.rs` runs it for real, including a page
that tries every way out and reaches nothing. The UI's side is
`crates/cagents-ui/src/page_snapshot.rs`.

## Building

The `cef` lane builds the host: `mise run check:cef` and `mise run
test:cef`. It resolves no UI or daemon package, and every other lane
must not resolve `cef-dll-sys`; `mise run check:isolation` checks both.

`scripts/cef-dist ensure` prepares the pinned CEF distribution once per host
under `CEF_PATH`, by default `/var/tmp/cagents-cef`. It downloads the
archive, checks its pinned SHA-256 and strips the libraries. The vendored
`cef-dll-sys` runs it and links libcef where it lies; see
`vendor/cef-dll-sys/README.cagents.md`. The host finds the runtime through
`CAGENTS_CEF_RUNTIME`, then beside itself, then at the directory it was
built against. The build host and this computer use the same path, so the
development runner prepares the distribution here too before it starts the
host.

## Packaging

The Linux archive, Debian package and AppImage ship the host in
`bin/browser/` (`/usr/libexec/cagents/browser/` in the package), beside the
runtime `scripts/cef-dist` prepared: libcef, Chromium's data and resource
files, the Vulkan loader, SwiftShader and `locales/`. They leave out the
SUID `chrome-sandbox`, the headers and the marker; CEF's `CREDITS.html`
ships as `share/doc/cagents/CEF-CREDITS.html`.

Ubuntu 23.10 and later restrict unprivileged user namespaces unless an
AppArmor 4 profile grants `userns` to the executable. The `.deb` ships
that profile (`packaging/apparmor/cagents-browser`) at
`/usr/share/cagents/apparmor/cagents-browser`; its `postinst` installs and
loads it at `/etc/apparmor.d/cagents-browser` only when `apparmor_parser`
accepts it (leaving older AppArmor 3 systems untouched), and `postrm`
unloads and removes it when the package is removed. Site-local overrides
belong in `/etc/apparmor.d/local/cagents-browser`. Cagents never ships a
set-user-ID `chrome-sandbox`.

`scripts/package-linux.sh` builds the host in its own Cargo invocation with
`CAGENTS_CEF_RUNPATH=origin`, so its RUNPATH is exactly `$ORIGIN` and it
names no directory of the build machine. Before packaging the runtime it runs
`scripts/cef-dist verify`, which checks every file against the SHA-256 the
preparation recorded, and it checks that every ELF in the tree stays within
the glibc 2.35 baseline. The package's Depends come from the libraries those
ELFs name as NEEDED and do not find beside them, mapped through
`packaging/cef-runtime-depends`; the packager fails on a library the table
leaves out and on an entry nothing needs. The release builder runs the
shipped host, cross-checks the Depends with `dpkg-shlibdeps`, and the offline
Ubuntu 24.04 smoke installs each package and has its host draw a page there.
`cagents-browser --self-test` does that on any installation, without a desktop:
it starts a snapshot host, draws a page and fails, saying why, if the page
comes back blank or not at all.

The release builder keeps the prepared distribution in its cache's `cef/`
directory, and the release workflow caches it by `scripts/cef-dist`'s hash. A
sharded release builds the host in the `editor` shard, beside the editor; the
assembling job prepares the same pinned distribution and verifies it before
packaging.

The macOS CEF bundle follows in a later phase of #5557.
