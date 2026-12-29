# Changelog

All notable changes to meshvpn. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and versions follow [Semantic Versioning](https://semver.org/) (before 1.0, a minor version may change
behaviour). Every release must have a section here: the release workflow refuses a tag without one and
puts the section at the top of the release notes.

Sections: **Added**, **Changed**, **Fixed**, **Security**, **Removed**. Security fixes say what an
attacker needed and what they could do.

## [0.34.41] - 2026-12-29

### Added

- `meshvpn desktop` on a Mac: Cmd works as Ctrl on the desktop (Cmd+C, V, X, A, Z, click...), and
  Cmd+V needs no click on the browser's "Paste" button. In a terminal, Cmd+C copies and Cmd+V
  pastes; Ctrl+C stops the program as always.

### Fixed

- `meshvpn desktop` in the browser: Ctrl+V pastes once. If V was let go before the browser had
  handed over its clipboard (always so with the "Paste" button of Safari and Firefox), the desktop
  took the key as held down and pasted again and again. On a Mac, the same happened to any key
  pressed together with Cmd.
- `@` and other characters typed with Option on a Mac no longer arrive as Alt+@.
- Text copied on the desktop reaches this computer's clipboard also where the browser allows that
  only right after a key or click (Safari), and pasting it on the desktop no longer brings back
  older text.
- `meshvpn console`: a line longer than the screen, such as an invite, is copied as one line in
  your terminal, without line breaks in it.

## [0.34.40] - 2026-12-28

The less urgent findings of the security audit behind 0.34.39. Old and new versions work together.

### Security

- Volumes: a node of a volume could slow down or block the others with extreme file lists (very deep
  directories, huge removals), and one with a damaged or changed disk could pass wrong data on.
  Lists have limits now, and every chunk read from another node is checked; a wrong one is fetched
  from the next node that has it.
- Shared files and volumes: a machine that connected and then said nothing could use up a node's
  connections. Waiting ones are limited in time and number.
- LAN devices: a member could name a device like another node's (`nas`) or give it the same address
  and so get its traffic. A name and an address now stay with the node that had them first.
- A member could make other nodes connect to addresses of its choice again and again (through its
  record or the rendezvous). Addresses where no meshvpn answers are left alone after a few tries,
  and mesh addresses written in IPv6 form are no longer tried as internet addresses.
- A client whose time was up could still use its invite for a new entry in the member list of a node
  that hadn't heard of it. It is turned away now.
- Nostr relays: what a relay sends is limited in size and number, and its error messages can't put
  control characters on your terminal. The same goes for answers to `meshvpn net why`, GPU
  reservations, and window titles and messages in `meshvpn desktop`.
- A local user could keep the daemon's control socket busy, or make the node send its record to the
  whole network many times a second with GPU reservations. Both are limited.
- `meshvpn desktop --screen`: "View only" set at the screen holds when the viewer connects again (for
  an hour), long names no longer push the buttons off the bar, and a viewer can't change the name
  shown there.
- `meshvpn desktop`: the viewer's address was readable for other users of the same machine for a
  moment (`--json`). Uploads never follow a link planted in the target directory.
- Windows: other users can no longer pose as meshvpn's control pipe, and a `C:\ProgramData\meshvpn`
  they made before meshvpn was installed is moved aside instead of being used.
- iPhone app: joining a network after leaving another starts with new keys.
- Releases: the tools used for a build have fixed versions, and none from elsewhere runs in the job
  that holds the release key.

### Fixed

- `meshvpn ban <name>` with several nodes of that name asks which one, instead of banning all.
- `meshvpn exec` and others name every node a password is for before asking for it.
- A file replaced by an upload in `meshvpn desktop` keeps its permissions.
- `meshvpn console`: pasted text arrives in one piece. Before, it was typed key by key: slow, every
  line ran at once, and in the node list the letters were taken as commands. What vim or tmux
  copy reaches your terminal's clipboard, and a key after an accidental Ctrl+B is no longer lost.
- The README says what the operators of Nostr relays can see, and what to do when `@` or brackets
  don't come through in the console on a Mac.

## [0.34.39] - 2026-12-28

Update every node soon: the first entry lets a node you copy from write to your machine. **Nodes
with 0.34.39 and older ones can't exchange shared files or volume data with each other**, so
update the nodes that use `share`, `fetch` or volumes together. Everything else keeps working
between old and new versions.

### Security

- `meshvpn cp` from a node: whoever controls that node could write to any file your account can
  write, through a link in what it sent, and could send files you hadn't asked for. Now only the
  files that were asked for and listed are written, and never through a link.
- Shared files and volumes: a member of the network that another node fetched from could pass that
  node's greeting on to a third node and fetch there in its name, also from volumes it had no
  access to. A greeting now counts for one server only.
- Shared files and volumes over a LAN: someone able to change traffic on the LAN could turn off
  its encryption and read what was fetched, or, without the kernel's TLS, change requests. What
  both sides offer is now part of the signed greeting, requests are authenticated as well, and
  the ways around the greeting for old versions are gone.
- A single-use invite that was used already: who had a copy of it could join with it by dating the
  use back, and the node that had joined lost its place. An earlier use now counts only when a
  trusted member confirms it.
- A banned node kept its open connections for shared files and volumes. They end with the ban now.
- A local user on a node could hold up the meshvpn daemon with a special file (a pipe, a device)
  in `~/.ssh`, or by locking `/etc/hosts.meshvpn-lock`.
- Dependencies with known problems updated (snow, curve25519-dalek, rsa, p521, russh,
  rustls-webpki, serde_bencode, url).

### Fixed

- In networks with more than about 300 members, a ban's new network key didn't fit into one
  message and reached nobody. It is sent in parts now; with more than 200 members, all of them
  need 0.34.39 for that.
- `meshvpn fetch` says why no holder could be reached.
- Volumes: a node whose disk was nearly full, or that couldn't read from the storage, tried again
  without a pause and kept the processor and the storage busy. It waits 30 seconds now.
- A new SSH key of a user on a node reaches the other nodes within seconds.
- `meshvpn lan add` and exit nodes work on kernels without the TCPMSS module (NVIDIA Jetson).

## [0.34.38] - 2026-12-22

### Fixed
- `meshvpn cp file node:~` put the file into a directory named `~` in the home directory instead
  of the home directory itself; `node:~/dir` likewise, also for downloads. `~` now means the home
  directory of the account logged in on the node.
- `meshvpn cp`, `exec`, `launch`, `gpu` and the MCP tools log in as each node's own default user
  without `-u`, as `meshvpn ssh` does (a `User` in ~/.ssh/config, else the user the node announces,
  `meshvpn ssh default-user`), instead of always the local account name.

## [0.34.37] - 2026-12-22

### Added

- In WSL, a browser on Windows reaches the mesh: meshvpn opens its SOCKS5 proxy on WSL's
  localhost (`127.0.0.1:1055`, further networks 1056, ...), which Windows' localhost reaches. Set
  the browser's proxy for mesh names to `socks5h://127.0.0.1:1055` and open `http://thor:9000`.
  Every network's names work through it (`thor.home`), and a plain name only another network
  knows too; when several networks have it (the same machine in two networks), the first that
  answers is used. Only mesh addresses are reached through it, nothing on the internet or the LAN.

### Fixed

- Several nodes behind one router no longer take the same port on it from each other (tagged as
  0.34.36, which was never published: GitHub had no Mac runner for its build). A FRITZ!Box grants a port that another device already has and then forwards it to whoever asked last, so with
  thor, a desktop and a WSL machine on one LAN, all three reported "TCP 7870 + UDP 7870 open on the
  router" while only one of them could be reached from the internet, and the forward moved between
  them every half hour. meshvpn now uses UPnP first and asks the router who holds a port before it
  takes it: a port forwarded to another device (or another network's daemon on the same machine)
  is skipped and the next one taken (8870, 9870, ...). PCP/NAT-PMP is used when UPnP isn't
  available. This also ends the switch between PCP and UPnP at every renewal.

### Changed

- A release goes out without the macOS archives when the macOS build can't run (macOS is paused).

## [0.34.35] - 2026-12-22

### Fixed

- A desktop in the browser no longer stays empty (meshvpn's dark grey) after the screen size changed.
  GNOME sets the virtual screen to its preferred size as it starts, and meshvpn sets it back to the
  browser's; on an NVIDIA Jetson with software OpenGL, GNOME then didn't paint the screen again until
  a window opened or moved. Now meshvpn has the desktop's compositor repaint the whole screen after
  every size change (also with Xfce, MATE and Cinnamon; nothing to do without a compositor).

## [0.34.34] - 2026-12-21

### Fixed

- A node in a network of more than 32 nodes no longer stays alone after a restart. Such networks
  link nodes on demand: each node keeps links to a few neighbours, picked among the nodes it sees
  online. Right after a restart it sees nobody online, so it picked no neighbours and dialed nobody,
  not even its bootstrap address (that is a known node's address, dialed through its record), and
  the others, who saw it offline, didn't dial it either. All nodes stayed offline until traffic to
  one of them happened to open a link. Now a node that sees nobody online dials every node with an
  address; once a link brings the network's state, it keeps the usual few links.

## [0.34.33] - 2026-12-17

### Fixed

- The daemon no longer leaves a defunct `nvidia-smi` behind each time the GPU driver doesn't answer
  in time. It asks every 30 seconds for the node's GPU use; a call over its 5-second limit was killed
  but never reaped, so a node whose driver hung piled up zombie processes (over a thousand were seen),
  and they stayed until the daemon restarted. Now a call that runs over is killed and reaped once it
  ends, and while one still hangs in the driver, no new one is started.

## [0.34.32] - 2026-12-16

### Added
- Sound in `meshvpn desktop` both ways: every session gets a speaker (🔊 in the browser) and a microphone of its own;
  🎤 sends the browser's microphone into the desktop, where programs see it as an ordinary microphone. Uses the
  user's PulseAudio/PipeWire, or a PulseAudio of the session's own where none runs (containers with `pulseaudio`).
- `meshvpn desktop do <node> <actions>`: the desktop for programs (test harnesses, coding agents), without a browser:
  screenshots (PNG), clicks, typing, key combinations, windows, starting programs, resizing, recording the
  desktop's sound and playing a WAV into its microphone; `--json` gives one result per action.
- `meshvpn desktop <node> --json` starts the viewer in the background and prints its link, port and pid; it ends
  10 minutes after its last browser tab closed.
- `meshvpn exec`, `cp`, `launch` (also `--detach`), `gpu` and `net check` work on nodes without an SSH key
  login: on a terminal they ask for the password once, use it for every node that refuses the keys (a node
  where it doesn't work asks for its own) and keep one connection per node for the command. Without a terminal
  (scripts, agents) nothing waits for input: the error is as before. The built-in SSH server (machines without
  an sshd) still takes keys only.

## [0.34.31] - 2026-12-15

### Changed
- `meshvpn desktop setup system` (or `xfce`, `mate`, `cinnamon`): the desktop is a plain argument now. The earlier
  `--desktop NAME` and `--xfce` still work.

### Fixed
- WebGL (web maps, 3D viewers) in the packed desktop's Chromium: it was started with the GPU switched off, which
  left it without WebGL at all; now it uses Chrome's own software renderer when there is no GPU.

## [0.34.30] - 2026-12-14

### Changed
- `meshvpn cp` survives breaks: after a lost connection it reconnects by itself and continues; run again,
  it skips the files that are already there (same size and time) and continues big files (16 MB and more)
  where they stopped, in both directions. `--timeout` is now the time without progress before giving up
  (600 s), no longer the whole copy's time, which ended long copies after an hour. The summary says what
  was sent and what was there already. The other side needs nothing new (shell, find, stat, tar, tail).

## [0.34.29] - 2026-12-10

### Fixed
- The machine's own desktop (GNOME) on machines without UPower (masked, as on some Jetson images): GNOME's
  power daemon crashed there and GNOME gave up with "Oh no! Something has gone wrong". meshvpn's sessions now
  run without GNOME's power and USB-protection parts; suspend and the battery stay with the machine's own login.

## [0.34.28] - 2026-12-10

### Fixed

- GNOME as the machine's own desktop locked its screen, and the lock never accepted the
  password (unlocking asks GDM, which doesn't know a session meshvpn started); once locked, it
  locked again on every start. meshvpn's GNOME sessions have the screen lock switched off (as the
  default of GNOME's own setting, for that session only) and don't count as idle. The user's
  logins at the machine keep their lock.

### Changed

- README and tutorial: the machine's own desktop (`sudo meshvpn desktop setup --desktop system`)
  is the recommended way to use the remote desktop.

## [0.34.27] - 2026-12-09

### Added

- `meshvpn desktop <node>` opens the machine's own desktop - GNOME on Ubuntu ("Ubuntu on Xorg"),
  the Raspberry Pi desktop, KDE - in a session of its own: the X11 session its display manager
  offers, without a monitor or anyone logged in at the machine. It is the default where there is
  one (a desktop chosen with `setup --desktop` still comes first); `--session system` asks for
  it, `sudo meshvpn desktop setup --desktop system` makes it the node's choice and installs the
  system's Xvfb where GNOME or KDE need it.

### Fixed

- The browser showed only "Disconnected" when the node refused a session (for example
  `--screen` with nobody logged in at the machine's screen): the reason stays readable now.
- A desktop that resized the screen to its own preferred size as it started (GNOME) showed a
  picture of the wrong size: meshvpn sets the browser's size again.
- "Xfce stopped right after starting" named Xfce for any desktop that failed to start.

## [0.34.26] - 2026-12-08

### Fixed

- The SSH server's host key on hardened machines (only ECDSA keys, only ECDH over NIST curves,
  AES-CTR, as on some boards): 0.34.25 couldn't ask such a server for its key and still
  published the ED25519 key from `/etc/ssh`, so ssh kept saying "REMOTE HOST IDENTIFICATION HAS
  CHANGED". meshvpn now offers every algorithm when asking, then tries `ssh-keyscan`, then the
  HostKey lines of sshd's configuration.

## [0.34.25] - 2026-12-07

### Added

- Rootless install on macOS: without admin rights, meshvpn installs for your user alone (binary in
  `~/.local/bin`, userspace mode) and runs as a launch agent that starts when you log in. The
  installer does this by itself for Mac users who aren't admins.

### Fixed

- `meshvpn install` emptied its own binary when started from `~/.local/bin` through a symlinked
  path (on macOS, a home below `/tmp`).
- `meshvpn up` for a network whose meshvpn already runs ends with a message instead of a second
  daemon.
- A freshly joined node whose invite address doesn't answer (the admin moved, or sits behind a
  firewall) and that nothing can reach finds the admins and the inviting node through the
  rendezvous (Nostr, DHT) and connects to their current addresses. Before, it waited until a
  member could connect to it.
- Port mapping over PCP (e.g. a FritzBox) keeps its external port: renewals every half hour and
  restarts asked the router with a new nonce, so it opened another port each time (and the
  published address changed), and stopping meshvpn didn't remove the old ones. Leftovers from
  before expire on the router within an hour.
- ssh to a node whose SSH server presents another host key than `/etc/ssh/ssh_host_ed25519_key`
  (e.g. only ECDSA keys enabled, dropbear, a container on port 22) failed with "REMOTE HOST
  IDENTIFICATION HAS CHANGED": meshvpn now publishes the key the server really presents.

## [0.34.24] - 2026-12-06

### Fixed

- Remote desktop in Chrome on macOS: when the browser takes the video without showing a picture
  (a gray screen), the viewer tries once more with Chrome's software decoder and otherwise shows
  the picture as tiles.

## [0.34.23] - 2026-12-05

### Added

- Sharing a machine's own screen (`meshvpn desktop <node> --screen`): a bar at the top of that
  screen shows who is watching (user and node), with **View only** (the viewers can only watch:
  no mouse, keys, clipboard, starting programs or file changes) and **Disconnect**. The viewers
  see "view only" in their bar.
- Sound of a shared screen in the browser (🔊 in the bar, on by default): what the machine plays,
  as Opus through the system's ffmpeg, or as PCM through `parec` where ffmpeg can't.

## [0.34.22] - 2026-12-04

### Fixed

- The source archive of the packed desktop (`meshvpn-full-sources-*`) is complete again: in 0.34.21
  the sources of 20 packages were missing, Chromium, PipeWire, libadwaita and parts of MATE among
  them. The release build now stops when a package's sources aren't found.

## [0.34.21] - 2026-12-04

(0.34.20 was not released: its build stopped at the packed desktop's browser being too old.)

### Changed

- The packed desktop comes with a newer Chromium (nixpkgs nixos-26.05 of 2026-12-02).

### Fixed

- Remote desktop from the console in WSL with mirrored networking: the browser in Windows now
  connects (it was refused because no Linux program is the other end of its connection).

## [0.34.19] - 2026-12-01

### Changed
- `meshvpn fetch` is much faster for folders of many small files (source trees, a `.venv`,
  images): small files now go many to a request, 16 requests are in flight instead of 8, and the
  sharing node no longer copies the object's whole file list for every file it serves. Measured
  over a LAN path: 22,000 files of 1–400 KB went from about 300 to 4,500–14,000 files/s
  (10 MB/s → 150–500 MB/s); large files stay at about 2 GB/s.
  Nodes that share with an older version still work; requests to them go one by one as before.
- `meshvpn share` hashes on all cores, and `fetch` creates the files and checks what is there
  already (resuming) on all cores: twice as fast on a 20-core test machine, more on larger ones.
- `meshvpn fetch` shows its progress: percent, bytes, speed and time left (a line kept up to date
  on a terminal, otherwise one every 30 seconds).

### Fixed
- `meshvpn fetch` on a rootless install refused every destination you own ("can be changed by
  others") and shared scratch directories like a world-writable `/mnt/tmp/...`. Without root,
  fetch writes with your own rights, as `cp` would, so these checks only apply to a root daemon now.

## [0.34.18] - 2026-11-30

### Added
- A node that joined from outside while all members sit behind a firewall that lets nothing in
  now gets connected automatically. Before, its invite named only addresses it couldn't reach, and
  it stayed on "No other nodes known yet". Now, while it knows no other node, it leaves its address
  in a shared place of the network on the Nostr relays, and members look there every 5 minutes and
  connect out to it. Status shows "announced as a new node". The members need this version too.
- Groundwork for an iOS app: the core can run inside an app, with packets passed in and out by
  the app instead of a TUN device. Phones use a battery-saving profile: about 10 packets a minute
  while idle instead of about 200. Nodes understand this profile and serve as anchors for phones.

## [0.34.17] - 2026-11-29

### Added
- Devices without meshvpn (NAS, printer, router, camera) reached through a node in their LAN:
  `sudo meshvpn lan add nas 192.168.1.20` on that node, then `nas.mesh` works from every node.
  Each device gets its own mesh address, so LANs with the same range don't clash, and only the
  devices named are reachable, not the rest of the LAN. `meshvpn lan` lists them; `meshvpn
  status` too. The node needs kernel mode; userspace nodes reach devices through the SOCKS proxy.

## [0.34.16] - 2026-11-29

### Added
- `meshvpn status` says when meshvpn runs in WSL2 with its default NAT networking: nothing from
  outside reaches the node then (a port forward on the router ends at Windows). It names the fix
  (`networkingMode=mirrored` in `.wslconfig`, `wsl --shutdown`, the Windows firewall), also in the
  "cannot reach any node" warning.
- `meshvpn status` names the Nostr relays that didn't take this node's entry, and why; the log
  says so too.

### Changed
- An entry that fewer than 3 Nostr relays took is put again in 2 minutes, not in half an hour:
  a node looking for it reads only the relays it reaches, so the two must overlap.

### Fixed
- The status note for a router without a public IPv4 address had a run of spaces in the middle.

## [0.34.15] - 2026-11-28

### Added
- **Nodes find each other again through Nostr relays** (on by default): the rendezvous entry that so far went only
  into the BitTorrent DHT (off by default) now also goes to five large public Nostr relays, over HTTPS like any
  website. That works through a company's proxy and an SSH tunnel and doesn't look like BitTorrent to firewalls.
  A node whose address changed (nightly reconnect, a notebook on another network) is found again without
  `dht = true`. Entries are encrypted and signed as in the DHT: relays see only noise and can't forge one.
  Invites carry a Nostr join hint, so two nodes neither of which can be reached meet that way too.
  `meshvpn nostr on|off`; `nostr_relays = [...]` in the config for other relays.

## [0.34.14] - 2026-11-26

0.34.13 was not published (a test failed in the release run: a routing loop, fixed here); its changes are in here.

### Added
- **`meshvpn autoupdate on|off`**: new releases are installed by themselves (off by default), on every network of
  the machine. Checked every ~6 hours and when another node runs a newer version, with the same signature checks as
  `meshvpn update`. When GitHub can't be reached - a proxy that wants a login in the browser, say - it tries again
  every 30 minutes, and `meshvpn status` says why. Switching it takes effect without a restart.
- **Records over UDP**: a node with no TCP link at all (TCP blocked, both sides behind NATs) now gets the other
  nodes' records, admissions, rosters, bans and key rotations over its UDP paths, and stays online for the others.
- **Relays over UDP**: a node that only UDP gets through to (TCP blocked by a firewall or VPN, both sides behind
  NATs) now relays for others and is reached through relays, over its direct UDP paths. Before, relays went over
  TCP links only, so such a node showed as "online" with path "-" and could not be reached from nodes without a
  direct path to it. Routes use TCP links as before; UDP paths fill in the nodes those don't reach.
- **Always a relay when there is no direct path**: when this node's picture of the network has no route to a node
  (its records lag behind), traffic goes to a node with a direct path that has a path to it.
- `meshvpn status` shows "no route from here (others see it)" instead of "-" for a node others report online
  that this node can't reach in any way; `meshvpn doctor` warns about it.

### Fixed
- **An invite two nodes used**: the node that came second is now told so by name - "this invite has already been
  used by <node> - ask an admin for a new one" - also when a member had let it in before hearing of the other one
  (it used to be dropped without a word), and `meshvpn status` shows it in red while links are still up. `meshvpn
  join` and `install` say it right away.

## [0.34.12] - 2026-11-25

### Fixed
- **Big packets could stop for good on paths with a small MTU** (VPNs, WSL2: "small MTU: splitting" in the
  status) until meshvpn was restarted on one side: once 32 split packets from a node had lost a part on the
  way, every further split packet from that node was refused. Small packets still passed, so typing and `ls`
  over ssh worked while bigger output (`top`, `nvidia-smi`) and desktops froze. Incomplete packets are now given
  up after 2 s. Both sides need this version.

### Added
- **GPU reservations count across networks**: on a machine in several networks, a GPU reserved in one is taken
  in the others too (`gpu reserve`, `launch --gpus`, the agents' `gpu_reserve`). Their nodes see it as "reserved
  in another network on this machine", without who holds it.
- **Desktop: a stuck session is stopped.** When the session stops responding for 30 s, or one of its programs
  hangs in the kernel for a minute (a GPU driver that no longer answers, a hung network drive), its programs are
  ended. The next session says why (and which program), and runs without the GPU; End session (⏻) to use the
  GPU again.
- **Desktop: the GPU is asked first.** If `nvidia-smi` doesn't answer within 10 s, the session runs without the
  GPU and says so. No video encoder test on GPUs that have none (A100, H100), and the test can no longer hold up
  the desktop.

### Changed
- The TCP/IP stack of userspace mode (smoltcp) is updated to 0.14, with many TCP fixes. Building meshvpn needs
  Rust 1.91.

## [0.34.11] - 2026-11-24

### Fixed
- **Userspace mode (containers, rootless): incoming connections could stop for good** until meshvpn was restarted,
  while the node still showed online with a direct path (ssh: "Connection timed out"). Two causes: a panic in
  the TCP/IP library on an unusual packet ended the stack, and now it starts again by itself (the open
  connections end); and a client's source port, once seen, was ignored for good, so a later connection that
  happened to use it again was never answered.

## [0.34.10] - 2026-11-24

### Added
- **`meshvpn forget --offline-since 70m`** (s, m, h, d): forgets only the nodes offline for longer than that, so a
  short outage doesn't empty the list. **`tag:<tag>`** limits it, and `--offline`, to the nodes with that tag, e.g.
  `meshvpn forget --offline-since 1h tag:godocker` leaves people's laptops alone. An older running meshvpn refuses
  both instead of forgetting every offline node.

## [0.34.8] - 2026-11-23

### Fixed
- **Further networks without sudo:** `meshvpn --net <name> ...` as a normal user said "this machine isn't in any
  network yet", because the further networks live in root's `/etc/meshvpn`. Their control sockets are now in `/run`
  next to the first one's, so `--net`, `status` ("also in: ...") and the list of networks work without sudo.

## [0.34.7] - 2026-11-22

### Changed
- **The install scripts** end a fresh install with a pointer to the GitHub repository, for a star if you like meshvpn.
  Updates of a machine that is already set up stay quiet.

## [0.34.6] - 2026-11-18

### Changed
- **`meshvpn ssh` explains missing people:** the grid lists only users that have an SSH key, so someone without one
  was simply not there. A node without any key is now marked "no SSH key", and the line at the bottom says how to
  get one into the list (`ssh-keygen -t ed25519` on that machine, then reopen the grid).

## [0.34.5] - 2026-11-18

### Fixed
- **Joining with a new invite while meshvpn runs:** it said "admitted", but every new connection still showed the
  old admission, so a node that members had turned away stayed out (`not admitted: ... the admission is too old and
  nobody vouched for it`) until meshvpn was restarted. The new admission now counts at once.
- **A node that reached no member in its first hour** was turned away for good (its admission was too old) and needed
  a new invite. It now makes a new admission from its invite as long as that is valid.
- **`meshvpn update` on a machine in several networks** updated the program but restarted only the first network's
  meshvpn: the others kept running the old version (`meshvpn --net NAME status` still offered the update, while
  `meshvpn update` said it was up to date). They are now restarted too.
- **sshd that doesn't read `/etc/ssh/sshd_config.d`** (RHEL 8 and its relatives): password-less logins needed
  `Include /etc/ssh/sshd_config.d/*.conf` added by hand. meshvpn now adds it at the top of `/etc/ssh/sshd_config`
  itself, and puts the file back if sshd doesn't take it.
- **The grid of `meshvpn ssh` didn't save the rules** when sshd couldn't be set up; now it saves them (they count for the
  built-in server, and for sshd once it is set up) and says what is missing.

## [0.34.4] - 2026-11-15

### Fixed
- **Volumes:** a `volume cp` of more than about an hour could lose files: a node deleted the chunks of files that
  weren't in the list yet once they were an hour old, though the copy commits them only at its end. Chunks of files
  never in the list now stay while any chunks come in; those of removed files go after an hour as before.
- **Volumes:** the account a user reads as is looked up once per 10 seconds, not for every chunk.

### Security
- **MCP:** tools that act (`exec`, copies, `launch`, `training_env`, `gpu_reserve`) need their nodes named
  (`all` too); before, a call without any reached every node, this machine included. Tools carry MCP's
  read-only/destructive hints, and every result says that names, notes and output from other nodes are data, not
  instructions (a member could write text for the agent into GPU names, object names or reservation notes).
- **Remote desktop:** the viewer's link (in the browser's arguments, visible to other local users) is redeemed only
  by a connection of the same user (Linux). Before, another local user who saw it first got the desktop.
- **Remote desktop:** a session makes sure the X socket it connects to is its own Xvfb's. Where `/tmp/.X11-unix`
  isn't root's (containers), another local user could put a socket there and get the session's cookie.
- **Exit node:** packets from the mesh to one of the exit host's other addresses (its public one) are dropped; the
  host is reachable by its mesh address, where an extension's filter applies.
- **Updates:** a build with an extension of its own releases installs only signed releases of it, signed for its
  repository. Before, its releases were checked against their checksum files only, which whoever could change the
  release could change too.
- **macOS:** the tunnel's descriptor is no longer inherited by programs meshvpn starts (SSH sessions).

## [0.34.3] - 2026-11-14

### Changed
- **Volumes:** files read in order through the mount are fetched ahead, a few 1 MB pieces at once, and sent to the
  kernel straight from where they arrived. One reader gets 2.1 GB/s instead of 1.1 GB/s (two nodes on one machine,
  no network limit); eight readers stay at 4.5 GB/s.

### Security
- **Volumes and shares over a LAN path:** the chunk server's connections are now encrypted and authenticated in both
  directions by the kernel (TLS records with AES-GCM; NICs that can, such as ConnectX-6 Dx and 7, do it themselves).
  Before, someone tapping the LAN could see the data read, and a node that still had the network key (a banned one)
  could forge answers and requests. The key comes from both nodes' own keys and both nonces of the connection. Without the
  kernel's `tls` module on either node, and towards nodes older than 0.34.3, the answers carry tags as before.

## [0.34.2] - 2026-11-14

### Security
- **Volumes:**
  - A user with SSH access to the lead could read any file of a volume. A commit naming the id of another file
    (from the file list) got that file's chunks under the user's own rights. Ids are now unique and lowercase,
    and a commit can't reuse one.
  - A user with SSH access to a node keeping chunks could replace the contents of any file, its storage files too.
    Chunks are no longer overwritten, and no chunks are taken for files in the list.
  - Volume access through `ssh allow` rules for a key alone needed only the public key: any node of the network
    could publish it. Such rules no longer count for volumes; rules that name the node do.
  - Over a LAN path, the answers of the chunk server were not authenticated, so someone on the LAN could forge file
    lists, states and chunk data. Every answer now carries a tag of a key both nodes derive from the network key;
    volume requests over a LAN need it (all nodes of a volume on 0.34.2).
  - The root daemon followed links in directories of the network storage (a user who could write there served
    `/etc/shadow`). Storage files are now opened part by part without links, within the storage's file system.
  - An admin could delete paths on every node with a volume document under a crafted name. Invalid definitions
    are ignored now.
  - Limits so another node's requests cost it about its own traffic: empty commits refused, at most 2 commits a
    second (20 at once); the file list 512 MB at most (one of 640 MB can be fetched now: 128 MB was too small
    for 1 million files); every answer sent within 60 s, a chunk within 30 s; at most 16 chunk reads per node at
    once; chunk uploads checked before their bytes are read; inodes counted as free space; arithmetic on offsets
    checked.
  - Copied out, files keep their mode (were 0644), and root copies out only into directories others can't change.
    The daemon checks that it took on the user's rights before touching the user's files.
- **UDP probes:** a node probes at most 16 addresses per peer (3 ports per address, no multicast). A peer that
  answers none for 2 minutes is probed every 5 minutes, and a record that keeps changing no longer keeps the
  probing fast. One member's record could make every node probe a stranger's address.
- **Liveness:** a neighbor's word that a node is alive counts only while that node's own record is recent. One
  member could keep dead nodes online everywhere.
- **Gossip:** copies of known records are dropped before any work under the lock, and requests for records
  and details are limited per link (about two copies of everything per 10 s).
- **Open networks:** new identities at most 4 a second (512 at once) and 1500 nodes in all. A node known
  for 10 minutes keeps its address against one that turns up later: identities made for that address took all of
  a node's addresses.
- **Userspace mode:** at most 1024 connections, 128 being opened, 32 new ones per address in 10 s; listeners
  for SYNs that never came go after 30 s; at most 4096 packets wait for the stack.
- **Handshakes:** 1024 slots, 16 per address, 32 per IPv4 /24 or IPv6 /48 (were 256 and 16 per address).
- The tags cost CPU on the LAN path: the serving node reads and hashes chunks instead of sending them straight
  from the file. Benchmark (two containers): eight readers 4.7 GB/s (0.34.1: 7.8, 0.34.0: 3.4), one 1.1 GB/s.
  Through the mesh, chunks still go straight from the file.
- **Exit:** while an exit is used, internet IPv6 is blocked (it went direct; needs `ip6tables`). If meshvpn
  crashes, nothing goes out directly until it is back; stopping it takes the routes away as before, and
  `uninstall` removes them in any case.

## [0.34.1] - 2026-11-14

### Added
- **Volumes go on taking changes when the node that keeps the file list is gone** (with three nodes or more): the
  next node of the group takes over within seconds, once most of the nodes take it as theirs and it has the newest
  list any of them has; back again, the first node takes the list back with what changed meanwhile. A change is
  confirmed once most of the nodes have it. `volume list` shows which node keeps the list. Update all nodes of a
  volume together (0.34.0 nodes don't know the new state request).

### Changed
- **Reading a volume's chunks from another node costs about half the CPU:** the chunk server sends them straight from
  the file (sendfile), and readers reuse their buffers instead of taking fresh memory for every read. Two containers,
  no network limit (`tests/volume/bench.py`): one reader 0.9 -> 1.4 GB/s, eight 3.4 -> 7.8 GB/s; CPU per GB with
  eight readers 1.64 -> 0.75 s on the reading node, 1.1 -> 0.28 s on the serving one.
- A commit is confirmed as soon as most of the volume's nodes have the new list: the lead tells them at once.
- The nodes of a volume follow changes within a second or two (were 3 s); a volume that could not start is tried
  again after 3 s (was 10 s), warning only when the reason changes.

### Fixed
- The e2e test `basics` waits for the first ping through a new tunnel instead of trying once.

## [0.34.0] - 2026-11-14

Volumes (experimental): the disks of a group of nodes as one file system, filled from network storage or by copying
files in from any node.

### Added
- **`meshvpn volume` (experimental, Linux):** `volume create NAME --nodes a,b,c [--from /storage/path] [--copies 2]`
  (admins) makes storage out of those nodes' disks, mounted read-only at `/volumes/NAME` on each (rootless:
  `~/volumes/NAME`, through fusermount3). With `--from`, every node copies its share of the network storage at once
  and reads the rest from the others; until then, and when a node is offline, from the storage. `volume cp` copies
  files in (2 copies of each chunk by default) and out, from any node, a laptop too; `volume rm` removes them;
  `volume list` shows the progress; `volume delete` removes the volume everywhere. In a simulated cluster (storage
  limited to 1 Gbit/s, three nodes) an epoch over 5 GB took 45 s from the storage; the nodes had copied the data after
  about 70 s, after which an epoch took 1-2 s (bounded by that machine's RAM, not by a real cluster's disks).
- **User rights for volumes:** only a user that could log in to the volume's nodes by SSH works with it; its files
  belong to its account there and keep their mode, which the mount enforces; it replaces and removes only its own
  files, copies in only what it can read and copies out only what it may read. The daemon handles the user's local
  files with the user's own rights (no sudo needed for `cp` and `rm`).
- The daemon raises its limit of open files (to the hard limit).

## [0.33.1] - 2026-11-14

Fixes from a security audit: the share server asks who is fetching, a node that is online keeps its name, and
invites keep working after the admins changed.

### Security
- **A malformed node id could stop a node for good:** a node id of 64 bytes with a non-ASCII character in it made
  the parser panic while the node's state was locked. The process stayed up, but everything that needs the state
  failed from then on (no status, no new links) until a restart. One frame per node was enough. Needed: membership;
  in a managed network the network key alone (through an admission). Ids are now parsed digit by digit, and a node
  whose state can no longer be used ends itself, so that the service starts it again.
- **The network key alone no longer opens the share server:** the server for shared objects (port 7871, also on the
  LAN) served everybody who could make a tag from a network key the node ever had: a banned node, a client whose
  time was up, or whoever kept an invite that was used long ago could download every shared object for as long as
  the node ran, and make it read data without limit. Needed: such a key and a route to the port. Every connection
  now starts with a hello signed by the fetching node, and only nodes that are members now are served. Test data is
  read for 60 seconds at most, idle connections close after 5 minutes.
- **A node that is online keeps its name:** if two nodes published the same name, the name (`gpu1.mesh` in
  `/etc/hosts`, and the SSH host key that goes with it) went to the one admitted first or, in open networks and
  among the nodes of the roster, to the one with the newer record. A member could so take the name of a running node
  and get the connections meant for it; a machine set up again was always the one admitted last. Needed:
  membership; a client invite was enough, also to make every node forget a node that was offline for 10 minutes. Now
  the node that has a name keeps it while it is online, whatever another node publishes. Once it is offline, a node
  of that name that is online gets it and keeps it (a machine set up again takes over from its old identity as
  before, with no step for anybody). A client (`invite --client`) never gets a name a node has, online or not, and
  never makes the others forget a node. `localhost`, `wpad`, `isatap`, `metadata` and the like are entered with
  `.mesh` only: as plain names they never point into the mesh. What stays as it is: a node (not a client) can take
  the name of a node that is offline - names are as trustworthy as the machines admitted as nodes.
- **A node no longer stays without admins when its invite's admins didn't sign the list in force:** a node took
  the list of admins (the roster) only if an admin it knew had signed it: a new node knew the admins its invite
  named, a node that was away those of the list it had. If another admin had changed the list since - one added
  later, or one that has left - the node never took it. A new node then stayed an open network for itself: every
  member could ban nodes on it, and `sudo meshvpn admin enable` there made it its own admin. A node that came back
  stayed with its old list, with admins that had been removed. Needed: nothing but an invite made before the admins
  changed, or a node that was off at the time. Now every admin gives its signed word for the list in force
  (kept and passed on with it), and a node takes a list that an admin it knows signed or gave its word for. A node
  that joined with an admin's invite is managed from the start: until the list arrives, only the admins of its
  invite are admins for it, and `admin enable` is refused. The admins need this version for their word to exist;
  older nodes ignore it.
- **Two lists of admins are reported:** every admin can remove every other, so a node that was offline when an
  admin was removed still follows that admin - if the removed admin reaches it first with a list of its own, the
  node keeps that list, and so do two halves of a network whose admins changed the list at the same moment. That
  can't be decided by the nodes themselves and stays as it is (README, Security). New: a node that sees a member
  with another list of its version, or a later one no admin it knows stands for, or that is turned away by a member
  as not admitted, warns in `meshvpn status` and its log: `<node> has another list of admins than this node`, with
  the way out (`sudo meshvpn join --force <invite>` on the node that is wrong).
- **Clients no longer become members for good:** when an admin changed the admins (`admin add`, `admin rm`) or left,
  every client known at that moment was written into the roster as a member, without an end. Needed: a client
  invite, and waiting. Clients now stay what their invite says. A client that got into the roster before is listed
  by `meshvpn status` without `(client: ...)`: `sudo meshvpn ban <name>` removes it.
- **`meshvpn cp`: a file name starting with `-` is a file:** in an upload, such a name reached `tar` as an option, and
  one of them runs a command. Needed: a file with such a name in a directory the user uploads with `dir/*` (also
  through the MCP tool `copy_to_nodes`). The name is now passed as `./-name`.
- **Built-in SSH server: 2 minutes to log in, and limits before that:** a connection that never logged in stayed open
  for as long as the other side liked, without a limit on their number: a member could use up the daemon's open
  files, after which `meshvpn status` and other commands failed until a restart (the control socket stopped
  accepting at the first error). Needed: membership; for the control socket a local account. Now a connection has
  120 seconds to log in, at most 16 per node and 256 in all may be waiting to, and the control socket and the SOCKS
  proxy go on accepting after an error.
- **Refused logins: the user name is filtered:** the name a client asked to log in as went unfiltered (up to about
  32 kB) into the log, `meshvpn ssh list`, `meshvpn doctor` and the MCP results: forged log lines, escape sequences
  for the terminal, text for an agent. Needed: membership (no login rule, no key). A name that isn't a valid user
  name is now shown as `(invalid name)`.
- **A shared object's name can't cut a node off:** a node that fetched an object advertised it under the name in its
  manifest, unchecked - with a name of more than 128 bytes or with control characters, every other node refused its
  record from then on, across restarts, until `meshvpn unshare`. Needed: membership, and the other node fetching the
  object (a shared file with a long name did the same without an attacker). Such a manifest is now refused, `meshvpn
  share` asks for `--name`, and objects stored with such a name are no longer advertised.
- **Exit node: no forwarding to Azure's and IBM's internal addresses:** 168.63.129.16, 161.26.0.0/16 and
  166.8.0.0/14 are public ranges, but answer only inside those clouds (as 169.254.169.254 does everywhere, which was
  refused already). Needed: membership and an exit node there.
- **Releases from before the signatures are never installed:** a release older than 0.27.0 was accepted with its
  checksum file alone, which whoever can change the release can change too. Official builds never took that path;
  a build from source could (it reports an old version). Needed: control of the releases on GitHub. A build from
  source now takes the desktop components of the newest release.
- **`deploy.sh`: one key line only:** the script checked only how the key returned by the device begins; a second
  line would have been written into `authorized_keys` on the jump host without `restrict` and `command=`. Needed:
  control of the device being set up. The key must now be a single `ssh-ed25519` line of base64, and is written
  from its parts.
- **`install.sh --full` stops without a checksum tool:** without `sha256sum` it went on unchecked (the normal
  path stopped). It now also takes `shasum`, and stops if there is neither.
- **russh 0.65.1** (RUSTSEC-2026-0495, in the SSH agent server of the library, which meshvpn doesn't use).

### Changed
- **Fetching from a node with this version needs this version:** an older node gets `could not get the manifest ...
  from any holder`, and its `net matrix --measure` shows no LAN throughput towards newer nodes. This version fetches
  from older nodes as before.

## [0.33.0] - 2026-11-13

A progress bar for meshvpn cp.

### Added
- **Progress bar for `meshvpn cp`:** on a terminal, `cp` shows how much of the copy is done, the rate and the time
  left, over all nodes at once (`to 2 nodes [########--------]  45%  54.0 MB / 120.0 MB  35.2 MB/s  0:02 left`),
  then a summary line. Uploads estimate the size from the files, downloads ask the other node first. Without a
  terminal, with `--json` and through MCP, nothing changes.

## [0.32.2] - 2026-11-13

Records can no longer make every node connect to other people's addresses.

### Security
- **Records can't make the network flood other people's addresses:** every node dialed every address a record named
  (up to 32), again and again while that node was offline, for up to a week. A member could list somebody else's
  server and the whole network kept connecting to it (here 4 connections per address and node within 90 s). Needed:
  membership. Now a node dials at most 8 addresses per record, each with its own backoff shared by all records that
  name it, and an address that answers without a meshvpn handshake isn't dialed again for 30 minutes. A host name
  counts with at most 4 of its addresses.

## [0.32.1] - 2026-11-13

Open networks: no admin without confirmation; saved rosters kept across restarts.

### Security
- **No admin takeover in open networks:** in a network created with `init --open` (or before 0.7), any member could
  run `admin enable` (or send a self-signed roster) and every node accepted it: that member became everyone's only
  admin and could leave out nodes, which then dropped out. Needed: the network key. Now a first roster from another
  node only applies once the owner of each machine confirms its signer with `sudo meshvpn admin trust <node>`;
  until then the node stays open and `status` / `admin status` show who wants to be admin. Networks created managed
  (the default since 0.7) were not affected: their invites name the admins.

### Fixed
- A restarted node could lose its saved roster and act as if the network were open: the node that created the network
  after any `admin add`/`rm`, and other nodes once a roster was signed by an admin their invite didn't name. The saved
  roster was checked against the first admins again; now it is restored as accepted before.

## [0.32.0] - 2026-11-12

3D on the GPU in desktop sessions without root.

### Added
- **3D on the GPU without root:** `meshvpn desktop setup --gpu` as a normal user installs VirtualGL for that user
  (in `~/.local/share/meshvpn/virtualgl`), and their desktop sessions render OpenGL on the GPU. On NVIDIA no system
  Xvfb is needed any more (VirtualGL drives NVIDIA's EGL without GLX in the session's X server), also in containers
  with only `/dev/nvidia*`. With the packed desktop (Xfce or MATE without root) OpenGL programs are started with
  `vglrun <program>`, since the desktop's own programs can't load VirtualGL. Tested on an RTX 3090 in Docker as a
  normal user.
- `meshvpn desktop setup --desktop xfce|mate` without root picks the desktop of the packed one instead of failing.

### Changed
- Private vulnerability reporting through GitHub is the preferred channel (`SECURITY.md`).

## [0.31.1] - 2026-11-11

Addresses without collisions and the rest of the scaling plan (1000 nodes: about 20 kB/s per node, computed).

### Changed
- **No more lost addresses when two nodes share one.** Mesh addresses are a 22-bit hash of the node
  id, so two nodes can get the same one (about 1 network in 9 at 1000 nodes); until now neither was
  reachable over IPv4 then. Both now restart with their next of 16 candidate addresses, which their
  record names. The shared address belongs to nobody from then on, so a member can't take over
  another node's address by claiming it too. Nodes before 0.31.1 still can't reach a moved node
  over IPv4 (over IPv6 they can: those addresses stay as they are).
- `meshvpn status` in networks over 32 nodes lists the nodes with a direct path and sums up the others;
  `meshvpn status --all` lists every node.
- The saved state (records of all nodes, a few MB at 1000 nodes) is written only when it changed, compact,
  and every 5 minutes instead of every minute in networks over 32 nodes.
- Networks beyond ~1500 nodes no longer lose their links every 10 s: a digest too large for one link
  message is not sent (logged once). Digests in parts are the next step for such sizes.

## [0.31.0] - 2026-11-11

Large networks no longer keep a full mesh, plus the remaining audit fixes for messages one member could abuse.

### Changed
- **Links on demand in networks over 32 nodes.** A node keeps links to 4 ring neighbours and 4 random nodes,
  and opens a direct path to any other node only when it sends to it; a path unused for 5 minutes closes.
  Before, every node kept a link to every other one. `net env` and `net matrix --measure` open the paths
  they need first. Networks of up to 32 nodes stay a full mesh. Link changes are announced in batches.

### Security
- **In open networks any member could hide any node** for 5 minutes at a time, again and again, with a
  forget message (every member may forget there). A node now forgets on another's word only nodes that are
  offline here, and in open networks only a version of the record it has (the node's next record brings it
  back). Tombstones of nodes it never knew are kept up to 4096.
- Admission claims sent again cost no signature checks (before: 3-4 per copy, from any member).
- Relayed packets and extension messages carry at most 8 hops, whatever the sender set (before: up to 255),
  and clients no longer pass on extension messages.
- The reason a node gives for turning another away is shown without control characters (no terminal escapes).

## [0.30.2] - 2026-11-11

More messages from one node that made others do far more than the sender's own traffic (found by an audit
after 0.30.1). Each needed a member node or client; items marked *local* also a user without root on a member
machine. **Upgrade all nodes**: older nodes still act on these messages.

### Security
- **`meshvpn net why` flooded the network** (*local*): a request and its answer went over every link of every
  node, as sent (padded to 64 KB: about 128 MB of traffic per request at 200 nodes). Both now go only along
  the route to the node they are for, re-encoded.
- **A key rotation could circle the mesh endlessly**: a node that could not open its copy of the new key
  passed the rotation on without remembering it, so every copy came back as new. In an open network any
  member could start that; in a managed one a ban could by accident. Such a rotation is no longer passed on.
- **No limit on new versions of a node's record or details** (*local*, through an empty measurement or GPU
  reservations): every version was checked and passed on by every node. Each node now takes a burst of 5
  new versions of another node's record (and of its details), then one per second; the digests bring the
  newest version a little later. A measurement towards no node no longer re-signs the record.
- **A node could be hidden from the network for up to 30 days** (*local*): 65 GPU reservations of no GPU made
  its record too big for the others to accept. A reservation now needs at least one GPU, each once.
- **Small requests, big answers**: an empty digest made a node send all records, and a request naming one
  record 2047 times got it 2047 times. Digests are now answered at most every 4 s per link, and each record
  is sent once per request.
- **Unbounded memory from throughput-test start markers**: each new test id was kept for 2 minutes. Now at
  most 16 tests at a time, 2 per sender.

## [0.30.1] - 2026-11-11

### Security
- **`meshvpn net matrix --measure` could flood the whole network.** Any user on any member machine (no root
  needed) or any member node could ask every node to send up to 256 MB of test data to every other node, also
  through relays, and repeat that every 20 s: enough to make links time out and nodes drop out (at 50 nodes,
  about 600 GB per request). Outsiders and clients could not. Now a node measures only from itself and only when
  its own owner asks: requests from other nodes are ignored and not passed on, test data needs root or the
  node's owner and named nodes (at most 16), goes only over direct paths (never through a relay) and stops at
  64 MB or 3 s per node. **Upgrade all nodes**: older nodes still act on such requests.

### Changed
- `meshvpn net matrix` shows what every node measured itself; `--measure` measures from this node to the
  named nodes. Each node checks round trips and LAN paths to the nodes it has a direct path to every 5
  minutes (before: to every node, also through relays). `--measure --mb 0` (round trips and LAN paths only)
  needs no root.

## [0.30.0] - 2026-11-11

### Changed
- **Networks of 200 nodes at under 50 kB/s per node** (0.29.2: 175 kB/s; 100 nodes 21 kB/s instead of
  64). A node's details (hardware and load, measurements, shared objects, GPU reservations) are
  signed and sent apart from its record, and again only when something others act on changes, else
  every 5 minutes. The record itself goes out every 5 minutes instead of every 30 s; who is online
  comes with the digests the nodes exchange every 10 s. A new link no longer sends all records
  (about 4 MB at 200 nodes, once per link): the new node pulls what it lacks, once. Nodes of 0.29.2
  and older keep getting full records every 30 s and see everything as before.

### Added
- **MATE without root**: `install.sh | sh -s -- --user --desktop mate` (or `sh meshvpn-full-<arch>.run
  --desktop mate`). The packed desktop now holds MATE next to Xfce (about 90 MB more: 750 MB to
  download, 2.3 GB unpacked); `--desktop` picks the one `meshvpn desktop` starts by default.

### Fixed
- Packed desktop: programs started from the browser bar found no session bus (MATE's terminal
  exited at once). The session's bus is now also at `$XDG_RUNTIME_DIR/bus`, where they look.

## [0.29.2] - 2026-11-10

0.29.0 and 0.29.1 were tagged but never released: their tests found bugs in the new gossip, fixed
here. A new node's name reached `/etc/hosts` and its route was set up up to 10 s late, and SSH keys
added just before a node linked up reached it up to 2 s late. In networks of up to 32 nodes, records
now spread as in 0.28 (every link-up re-announces at once).

### Fixed
- A client renewing its time (`meshvpn join <new client invite>`) could stay unreachable for up to
  a minute: the others had dropped its record when its time was up and refused the copy that came
  before the renewal. It now sends its record again right after the renewal.
- Two networks on one machine could lose each other's names in `/etc/hosts`: both meshvpn
  processes rewrote the file at the same moment, each without the other's block. The rewrite now
  takes a lock (`/etc/hosts.meshvpn-lock`).

### Added
- **Xfce without root again**: `install.sh | sh -s -- --user --desktop xfce` puts meshvpn, Xfce and
  Chromium into `~/.local`, for machines and Docker images without root. It is the packed desktop
  of 0.22 (`--full`), which 0.23 had dropped by mistake. `meshvpn doctor` warns when its browser is
  older than 30 days. The README shows how to build it into a Docker image.
- `tests/load/run.py`: a load test with one container per node (and `--old-binary` for a network in
  mid-upgrade); the numbers are in `docs/design-scaling.md`.

### Changed
- **Networks of 100 and more nodes.** Records of other nodes are no longer flooded to every link:
  nodes exchange digests (which record versions they have) and pull what they miss, and forward a
  record only to a few links. A node lists at most 32 of its links in its record, and re-announces
  it at most every 2 s while links come and go. Records that bring nothing new are dropped before
  the signature check. Measured at rest per node: 50 nodes 17 kB/s instead of 738 kB/s, 100 nodes
  66 kB/s instead of 10 MB/s; 200 nodes now work (175 kB/s), where before the test machine ran out
  of memory. Networks with older nodes keep working: those still get every record as before.
- `install.sh --desktop` without root no longer aborts the whole install: Xfce comes as the packed
  desktop, MATE and Cinnamon are skipped with a warning and meshvpn is installed without them.

## [0.28.2] - 2026-11-09

### Changed

- `meshvpn desktop <node>` and `d` in the console no longer open a browser by themselves (under WSL
  that started an X browser). They print the link, clickable in the terminal; `--open` opens a
  browser as before. `--no-browser` is still accepted.

## [0.28.1] - 2026-11-08

The first release that meshvpn update verifies through the release key alone. Machines on 0.27.x
can't check that and refuse it: reinstall there (`curl -fsSL
https://github.com/PlugOvr-ai/meshvpn/releases/latest/download/install.sh | sudo sh`, configuration
kept). 0.28.0 updates as usual; 0.26.0 and older don't check signatures and update as before.

### Added
- `meshvpn dht on|off`: switches DHT rendezvous on or off and restarts meshvpn, on every system. Before,
  the README said to add `dht = true` to the configuration, which already holds `dht = false`: the
  key twice, and meshvpn refused to start ("duplicate key").
- `meshvpn restart`: restarts meshvpn's service the same way on Linux (systemd, or the background
  daemon without it), macOS (launch daemon) and Windows (scheduled task); all of the machine's
  networks, or the one of `--net`.
- **Several networks on macOS**, as on Linux: `sudo meshvpn --net <name> init` (or `join`) puts a
  Mac that is in a network already into a further one. Each further network gets its own
  interface, a route per node of it, its own names (`<node>.<name>.mesh`) and its own launch daemon
  (`ai.plugovr.meshvpn.<name>`, log `/var/log/meshvpn-<name>.log`).

### Changed
- **Nodes find each other again faster after one of them moved** (another Wi-Fi, a mobile network):
  in the first quarter of an hour after a node is gone, the others look it up in the DHT every 30
  seconds instead of every 2 minutes, and a running hole punching attempt switches to addresses
  found meanwhile instead of keeping the old ones for a minute. Before, this took 5 to 6 minutes.
- `meshvpn status` shows what happens meanwhile: `reconnecting to <node> (last seen …, looked up …
  ago, trying …)`, and on a new node `joining: waiting for the inviting node at …`.
- Windows: the DHT entry carries the machine's temporary IPv6 addresses (as on Linux and macOS),
  so a Windows node that moved can be found again over IPv6.

### Fixed
- **`init --force` and `join --force` now really leave the old network.** Before, the running
  meshvpn (service, launch daemon or scheduled task) kept going with the old keys, so the machine
  stayed reachable in the old network, and it kept writing the old network's state over the new
  one (an `init --force` could lose its admin that way). Now the old meshvpn stops before the new
  configuration is written, and the service starts again with the new one.
- `meshvpn leave` no longer hangs when the running meshvpn doesn't answer: after 15 seconds it
  leaves without telling the network, and stops meshvpn as usual.
- macOS: password-less SSH logins work again after an update. meshvpn's own sshd entry from before
  (with `/usr/local/bin/meshvpn`, a link there) was taken for someone else's ("sshd already uses
  AuthorizedKeysCommand ... meshvpn can't add its own"); it is now brought up to date.
- The warning about another interface in 100.64.0.0/10 no longer names this machine's own other
  networks on macOS (whose interfaces macOS names `utunN` itself).

## [0.28.0] - 2026-11-08

### Security
- **Releases are signed automatically, with two levels of keys.** Offline root keys (built into
  meshvpn) certify a release key until a date (`release-key.cert`, in every release); the release
  workflow signs with that key, which only `v*` tags can use, on GitHub's own runners. A release
  key that leaks is replaced without an update of meshvpn: it stops counting at its expiry date,
  and at once where it is listed as revoked. An expired key never signs an update. Releases
  signed by a root key still verify.
- Only maintainers may create, move or delete `v*` tags.

### Added
- `scripts/verify-release.sh`: checks a release by hand, as `meshvpn update` does.
- `scripts/certify-release-key.sh`: certifies a release key with a root key.

## [0.27.2] - 2026-11-08

### Added
- `desktop setup --gpu` takes the VirtualGL package from `MESHVPN_VIRTUALGL_DIR` if it is there (machines
  without internet); it is checked against the same checksum as a download.

### Changed
- README: a note that meshvpn is early (before 1.0) software, provided as is, at your own risk.
- `net matrix`: the age of a measurement in the largest unit that fits (`17m`, `5h`, `2d`), not in
  seconds. `--json` still gives seconds.
- The end-to-end tests take VirtualGL from a cache instead of GitHub (a GitHub outage failed
  them for 0.27.0 and 0.27.1).

## [0.27.1] - 2026-11-08

The first release with the changes of 0.27.0: that tag's build failed on macOS and was not
published.

### Fixed
- The macOS build (an SSH-server helper that only Linux uses).
- `desktop setup --gpu` tries the VirtualGL download again when GitHub's servers answer with an
  error.

## [0.27.0] - 2026-11-08 [not released]

### Security
- **Signed releases.** From this version on, every release has `SHA256SUMS.sig`, an Ed25519
  signature of `SHA256SUMS` made with a release key that the build machines don't hold.
  `meshvpn update` and `meshvpn desktop setup` install a release from 0.27.0 on only if the
  signature verifies against the keys built into meshvpn. The signature names the version, so an
  older release's checksums can't pass for a newer one's. Before, the checksums came from the same
  release as the files, so whoever could change a release could also change its checksums. How to
  check a download by hand: `SECURITY.md`.
- **Invite tickets are bound to the invite.** Admission tickets travel inside every claim, so every
  member of a managed network saw them, and could use a multi-use ticket's remaining uses, or
  race a new node's claim during its first hour. A ticket now names a one-time key whose secret
  is only in the invite, and a claim counts only if that key signed it for this node and this
  time. Invites made before 0.27.0 still work. A new node needs 0.27.0 to join with a new invite.
- **SSH server: locked and expired accounts.** The built-in SSH server let accounts in with keys
  after `passwd -l` (on an account that had a password) or after the account expired
  (`chage -E`, `usermod -e`). Both now refuse the login, as sshd does with PAM. Accounts without
  a password (`!` or `*` in `/etc/shadow`) can still log in with keys.
- **Windows: `C:\ProgramData\meshvpn` belongs to the administrators.** It was readable by every
  local user (with the node's private keys), and a folder planted there before installation
  stayed the planter's. Now its owner is the Administrators group, and only Administrators and
  SYSTEM can open it or anything in it, also if it existed before. Windows is not released at
  the moment; this has to hold before it is.
- **UDP probes: replays aren't answered.** A recorded probe sent again, from any address, made
  the node send answers at that address (a reflection). Probes seen before, or more than two
  minutes behind the sender's newest, now get no answer.
- **Split UDP datagrams: no crowding out.** The id prefix in a datagram's parts is no secret, so
  anyone could fill a node's room for unfinished datagrams in another node's name. Parts from a
  node's current UDP path now always find room, every sending address has its own limit, and
  the parts of one datagram must all come from one address.
- **Several networks: address clashes are checked again when the first network changes.** A node
  that joined the machine's first network later, with an address a further network already used,
  wasn't noticed until that further network's own nodes changed.

### Changed
- The release workflow refuses a tag without a section in this changelog, and puts that section
  at the top of the release notes.
- GitHub Actions are pinned to commit SHAs, not tags.

### Added
- `scripts/sign-release.sh`: signs a published release (run where the release key is).
- `CHANGELOG.md`.

## [0.26.0] - 2026-11-07

### Added
- **Joining through hole punching.** A new node meets the inviting node even if neither can
  reach the other (a home router without a port forward, a mobile network). The invite carries
  a join hint: a secret slot, the inviting node's id and IPv6 addresses. Until it has met
  anyone, the new node puts its addresses into the DHT at a place derived from the network key
  and the slot, and tries the inviting node's. The inviting node looks there while the invite
  is open. Needs `dht = true` on the inviting node; the new node uses the DHT for this one
  meeting, whatever its own setting.

## [0.25.2] - 2026-11-07

### Changed
- Rendezvous: lookups every 2 minutes while a node is alone or a peer has been offline for less
  than 15 minutes. After a publish, a read-back checks that the entry is there. Republishes
  after 2 minutes if fewer than 8 DHT nodes stored it.
- Hole punching tries all known addresses of a node at once, and takes them from the newer
  source: the DHT entry or the node's record.

## [0.25.1] - 2026-11-07

### Security
- Only temporary (privacy) IPv6 addresses go into the DHT entry, never the stable one that
  would let anyone with the network key follow a machine around.

### Added
- `punch = false` switches hole punching off.

### Changed
- Slower retries towards nodes that stay offline: eagerly for 15 minutes, then only in the first
  minute of every five (by the clock, so both sides try at the same time).

## [0.25.0] - 2026-11-07

### Added
- **Hole punching over IPv6.** Two nodes behind stateful firewalls (no port forward, mobile
  networks) connect directly: UDP probes, and a TCP simultaneous open from the listen port that
  becomes the link. The addresses come from the rendezvous and the nodes' records. On by
  default, off with a socks proxy or `no_outbound`.

## [0.24.1] - 2026-11-07

### Added
- `meshvpn leave` and `meshvpn networks leave <name>`: leave a network, also the machine's
  first one. The last admin must make another node admin first; an admin with other admins
  hands over.
- `status` shows who is admin.
- The status hint when a router refuses automatic port forwarding.

### Security
- Port mapping: answers only from the gateway, size limits, router texts cleaned before they are
  shown, no permanent leases, mappings removed at shutdown.
- STUN: answers count only with the right transaction id and from the server that was asked.

## [0.24.0] - 2026-11-07

### Added
- **Automatic port forwarding** on the home router (PCP, NAT-PMP, UPnP IGD), for nodes with a
  listen port. Off with `port_mapping = false`.
- **STUN**: a node learns its public address while no peer tells it.
- **DHT rendezvous** (off by default, `dht = true`): nodes find each other again after their
  addresses change, without a server. Each node publishes an encrypted, signed entry in the
  BitTorrent Mainline DHT, at a place only members can derive.

### Security
Fixes from the audit of 7 November 2026:
- Forgetting a node needs a signature: by an admin in managed networks. Before, any member could
  erase any node, admins too, from the whole mesh for good.
- Witnessed claims: expiry and dates are checked, witnesses must be admins, or members while the
  ticket is valid, and a late claim can't push out an earlier one. Before, a member could reuse
  any ticket it had seen to admit new identities.
- Duplicate names are settled by admission order, not by a sequence number the sender chooses
  (which let a member take over another node's name in `/etc/hosts` and `known_hosts`).
  `admin add` and `exit use` refuse an ambiguous name.
- Replay protection for data packets: a window per sender, the sender's id in the nonce, the
  session number kept on disk. A replayed datagram used to move a direct path to the attacker.
- Several networks on one machine: addresses that clash with the first network are withheld,
  and spoofed sources from them dropped.
- A LAN path is proven by an authenticated UDP answer, not by any TCP answer.
- Relay routes use only links both ends name.
- Limits: fragment sizes and slots, handshakes before authentication (per IPv4 address or IPv6
  /64), measurements (none from clients, one every 20 s). Loopback, link-local and v4-mapped
  endpoints are filtered.
- Built-in SSH server: proxy credentials aren't passed to sessions, port forwards are opened as
  the account, `nologin`/`false` accounts can't log in, `authorized_keys` is opened without
  following links.
- Sharing: chunks are served only if their hash matches, from regular files only. `fetch` hands
  only what it created to the user and refuses destinations others can change.
- Desktop: pinned VirtualGL checksums in a private temporary directory, `zypper` checks
  signatures again, the viewer link token is single-use, the desk locks after 15 minutes idle,
  desk-only messages are refused in `--screen` mode, setuid bits are stripped from the bundle.
- GPU leases belong to whoever made them. Env names are checked in `launch`. The install and
  deploy scripts fail without a checksum tool; `deploy.sh` no longer uses `/tmp`.
- Dependency updates (rustls, rustls-webpki, webpki-roots, tokio and others with advisories).
- Workflows: read-only permissions by default.

## [0.23.0] - 2026-11-06
### Added
- Desktop at the desk (the login screen), Xfce, MATE and Cinnamon, 3D on the GPU (VirtualGL),
  H.264 encoded on the GPU.

## [0.22.5] - 2026-11-06
### Added
- `meshvpn desktop --screen`: share the machine's own screen, one monitor at a time.

## [0.22.4] - 2026-11-06
### Fixed
- Desktop: Chrome opens in the remote desktop, not on the machine's own screen.

## [0.22.3] - 2026-11-06
### Added
- `net matrix` shows the LAN path's own throughput next to the mesh's.
### Changed
- `desktop setup` takes the bundle from meshvpn's own releases, also in the enterprise build.

## [0.22.2] - 2026-11-06
### Added
- Tab completion for bash (commands, options, node names, tags).
### Fixed
- Desktop: AltGr characters, proxy settings for desktop programs.

## [0.22.1] - 2026-11-06
### Fixed
- LAN paths between pods; accounts with large uids count as people (keys published).

## [0.22.0] - 2026-11-06
### Added
- IPv6 in the mesh: every node has an address in its network's own prefix.
- macOS and Windows builds, CI and releases again.

## [0.21.0] - 2026-11-06
### Added
- Several networks on one machine.

## [0.20.0] - 2026-11-05
### Added
- `net why`: why there's no direct connection to a node.
- `ssh allow` takes public keys; the built-in server honours `authorized_keys`.
### Changed
- Packed desktop: Chromium instead of LibreWolf.

## [0.19.1] - 2026-11-05
### Fixed
- Release: the packed desktop's files arrive as files.

## [0.19.0] - 2026-11-04
### Added
- `install.sh --full`: everything in one file (Xfce and a browser), with or without root.
- Extensions see where nodes accept connections.

## [0.18.0] - 2026-11-01
### Added
- Clients: a user's computer as a member for a time (`invite --client <user> --client-for 12h`).
- `net check` before distributed training.
### Changed
- CI and releases for Linux only for now (macOS and Windows paused).

## [0.17.0] - 2026-10-31
### Added
- `SECURITY.md` (private reporting, response times); a CycloneDX SBOM in every release.
- Extensions: extra host names, torchrun arguments.

## [0.16.1] - 2026-10-31
### Added
- meshvpn as a library with an extension interface; `install.sh --enterprise`.
### Fixed
- `install.ps1` in Windows PowerShell 5.1.

## [0.16.0] - 2026-10-30
### Added
- Direct paths over IPv6; a NAT check in `status` and `doctor`.

## [0.15.1] - 2026-10-30
### Fixed
- `meshvpn ssh` on macOS offers the Mac's user accounts.

## [0.15.0] - 2026-10-24
### Added
- macOS (utun, launchd) and Windows (Wintun, scheduled task) support.

## [0.14.1] - 2026-10-15
### Fixed
- Desktop bundle: fallback source for X.org, checksums verified.

## [0.14.0] - 2026-10-15
### Added
- Exit nodes: internet through another node of the mesh.

## [0.13.5] - 2026-10-11
### Added
- `meshvpn connect`: a firewalled network connects to a node outside it.

## [0.13.4] - 2026-10-11
### Security
- Stricter record validation, address ownership, safer file transfers.
### Added
- `meshvpn guide`: instructions for AI agents.

## [0.13.3] - 2026-10-08
### Added
- Default login user per node.

## [0.13.2] - 2026-10-06
### Added
- Distributed training tutorial; throughput tests over the data path.

## [0.13.1] - 2026-10-06
### Added
- Desktop file browser and image viewer; versions in `status`.
### Fixed
- Small-MTU paths.

## [0.13.0] - 2026-10-06
### Added
- Xfce desktops.

## [0.12.2] - 2026-10-06
### Fixed
- Direct UDP paths with a small MTU: big datagrams are split.

## [0.12.1] - 2026-10-06
### Changed
- No automatic updates; `console` logs in like plain ssh.

## [0.12.0] - 2026-10-06
### Added
- `meshvpn console`; desktop links over SSH.

## [0.11.0] - 2026-10-05
### Added
- `meshvpn desktop`: remote desktops in the browser.

## [0.10.1] - 2026-10-05
### Added
- Reasons for refused SSH logins and turned-away nodes; expired invites fail at join.

## [0.10.0] - 2026-10-05
### Added
- Built-in SSH server for machines without sshd.

## [0.9.0] - 2026-10-05
### Added
- Rootless installs; the end-to-end test suite.

## [0.8.0] - 2026-10-04
### Added
- `meshvpn doctor`; GPU reservations.

## [0.7.0] - 2026-10-04
### Added
- Managed networks: admins, single-use expiring invites.

## [0.6.0] - 2026-10-04
### Added
- Direct UDP paths with NAT traversal.

## [0.5.1] - 2026-10-04
### Added
- Training launcher (`launch`, `jobs`).

## [0.5.0] - 2026-10-04
### Added
- Tags, inventory, `exec`, `cp`, `--json`; network matrix, LAN paths; sharing datasets; MCP server.

## [0.4.0] - 2026-10-04
### Added
- Userspace mode for containers without NET_ADMIN or `/dev/net/tun`.

## [0.3.4] - 2026-10-04
### Added
- The system's proxy in `install.sh` and for updates.

## [0.3.3] - 2026-10-02
### Added
- `meshvpn rename`.

## [0.3.2] - 2026-09-28
### Fixed
- SSH logins: keys without a .pub file are published, no duplicate key lines.

## [0.3.1] - 2026-09-28
### Added
- SSH logins for everyone, settable at install time.

## [0.3.0] - 2026-09-27
### Added
- Password-less SSH between nodes, with a console editor.

## [0.2.2] - 2026-09-27
### Fixed
- Installing the service takes over from a meshvpn started by hand; "Resource busy" explained.

## [0.2.1] - 2026-09-27
### Fixed
- `deploy.sh` unpacks the release archive correctly.

## [0.2.0] - 2026-09-27
### Added
- Banning nodes, self-update, `deploy.sh` for offline devices, forgetting offline nodes.

## [0.1.1] - 2026-09-27
### Added
- A warning when another interface (e.g. Tailscale) uses the mesh address range.

## [0.1.0] - 2026-09-27
### Added
- First release: a decentralized mesh VPN with reverse SSH tunnels.
