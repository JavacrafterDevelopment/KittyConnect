# Portside

Formerly KittyConnect. Only the name you see changed: the program and its
folders keep their old names (`KittyConnect.exe`, `KittyConnect.app`,
`KittyConnectData`, the `KittyConnect` folder the Launcher installs into), so
updates swap in place and everything you saved carries over, and codes still
start with `kitty:`.

Portable peer-to-peer file sharing, port opening, shared folders and voice/text rooms, with a Hub that ties
them together for a group of friends, for Windows and macOS, built in Rust on
top of [TailCat](https://github.com/tailscale/tailcat), Tailscale's open-source
"netcat over WireGuard". It needs no account, no install, and no router setup.

## Use it

Copy the `KittyConnect` folder anywhere, such as a USB stick, another PC, or a zip
sent over Discord, and run `KittyConnect.exe` (or `Start KittyConnect.bat`,
which does the same; the Launcher offers both).

**On a Mac** (macOS 11 or newer, Apple Silicon or Intel): install it from the
Launcher, or open `Portside-macos.dmg` and drag it to
Applications (or unzip `KittyConnect-macos.zip` anywhere and open
`KittyConnect.app` or `Start KittyConnect.command`). The app isn't notarized by
Apple, so the first time macOS says it can't check it: right-click
the app (Finder shows `KittyConnect.app` as Portside) and choose **Open** (on macOS 15, open it once, then press
**Open Anyway** in System Settings → Privacy & Security). The Launcher does
this for you. Everything works as on Windows, except:

- **Going live** (sharing your screen or a window) needs macOS 12.3 or newer,
  and sharing its sound macOS 13 or newer. The first time, macOS asks for
  **Screen Recording** permission (System Settings → Privacy & Security →
  Screen Recording); quit and reopen Portside after turning it on. **Watching**
  others needs macOS 13.3 or newer.
- **Network permission** is a Windows Firewall fix and isn't shown. The Mac
  firewall is off unless you turned it on; if it is, macOS asks the first time
  Portside connects. macOS 15 may also ask to let Portside find
  devices on your local network: allow it, or direct connections between
  people on the same network fall back to Relay.
- macOS asks before Portside uses the microphone (the first time you join
  voice) and before it saves into Downloads (the first download).
- Shortcuts use ⌘ instead of Ctrl.

The first time it opens, it asks for your name (and remembers it, in the data
folder). The box shows a random suggestion in grey: press **OK** to use it, or
type your own. Your name is used everywhere
in the app (shown top right; click it to change it). It's what people see in
rooms, and the host of a port or file share you join sees it next to how
you're connected. It only travels inside the encrypted TailCat tunnel.

**Hub** (the first tab): one code for your group, so nobody copies a code for
each thing.
- *Start a hub*: give it a name (everyone who joins sees it) and pick
  **Temporary** (a new code every time; closing it deletes it) or **Saved**:
  scroll the weeks, days and hours (like a clock's timer) for how long to
  keep it, up to 13 weeks. Send its code (`kitty:hub:…`) to your friends
  once, or paste a friend's hub code and *Join hub*. Everyone in it is listed
  by name, each with **Direct** or **Relay** and their ping. Hubs use
  TailCat's post-quantum (hybrid) handshake, so everyone in one needs
  Portside 0.18 or later; an older app, or a hub code from one, is told to
  update.
- *Saved hubs* keep the same code until they expire, so friends join with one
  press whenever it's open. Joining one saves it on your PC too, by itself:
  your copy expires when the hub does, you get your own code for it, and it
  goes into the hub's address book, which everyone who saved it keeps. Then
  any of them can **Open** it, and **Scan** shows who has it open right now,
  by name, to **Join**: each one the moment they're found, while the rest
  are still being checked ("This can take some time"). Open checks first
  ("Please wait… checking to see if this hub is already online"): the first
  copy it finds is offered at once, to join; your own copy only opens when
  nobody has it open. Joining (or Cancel) stops the checks still going.
- The saved hub you're in shows everything in its own tile, under **Saved
  hubs** (right below Start and Join): whether it's open, its code, and who's
  in it with their ping.
- Closing a saved hub you host hands it over: whoever has been in it longest
  (of those who saved it) opens their copy, and everyone moves there by
  themselves. A moment later your app scans and finds them. If the host's
  PC goes away without a word instead (it restarted, crashed or lost its
  connection), everyone's app notices within 25 seconds of silence and, 15
  seconds later, picks the same person to take over. If that person's copy
  doesn't come up, everyone goes to the next one in line.
- Two copies open at once (say you were away, opened yours, and a friend had
  taken over meanwhile) join up by themselves: whoever hosts a saved hub
  looks for other open copies of it now and then (soon after opening, then
  every minute), and the one with fewer people in it moves everyone to the
  other by itself, no questions asked (the same: the one with the lower code
  stays). Only the hub moves: voice rooms, games and anything else you have
  open carry on.
- The address book keeps itself up to date. Away for a couple of weeks while
  friends added friends? Joining anyone's open copy, or just scanning,
  brings in everyone added since (and Scan then looks for them too). Each
  entry and each deletion carries when it happened, and the newest wins, so
  your old copy can't bring back an old name or someone who was deleted.
- **Close** (red) turns your copy off; it stays saved. **Delete…** is behind
  **⋯** on the tile, so it isn't pressed by accident: it deletes the hub
  just for you (your code leaves everyone's address book) or **for everyone**
  in it right now (anyone in it can; whoever isn't keeps theirs until it
  expires). A temporary hub only has **Delete hub**. Expired hubs delete
  themselves, keys and all.
- *Invite*: whatever you have open (a voice room, a file share, ports, a game
  server, a shared folder) is listed with **Invite everyone**; tick people
  under **Send to** to invite only them. Port invites carry the port numbers, so friends
  join with one press.
- **Show in hub**: a switch next to each thing in the Invite list (and in a
  voice room's invite box and menu), one for each kind: rooms, file shares,
  ports, game servers and folders. While it's on, whatever of that kind you
  have open shows up for everyone in the hub, under **Open in the hub**, to
  join with one press, including people who join the hub later: nobody needs
  inviting again. It goes away when you close the thing. Portside remembers
  the switches.
- Rooms, file shares, ports, game servers and folders shared through a hub
  still get new keys every time; only the hub itself can be saved.
- *Invites* you get show up in the Hub tab (under Saved hubs), and in the
  bottom right of whatever tab you're on, where they stay until you answer
  **Join** or **No**. Nothing is joined until you press **Join**; it then
  connects in that thing's own tab, the same as pasting its code there.
- The host can **Remove** someone (they could join again with the code; to
  keep someone out, close the hub and send a new code to the rest).
  **Close hub** disconnects everyone.
- **Connections** lists everything connected anywhere in the app: each share,
  port, game server, folder, room and the hub, who's on it and how each is
  connected, with a button to drop it (the same as that tab's own Stop or
  Leave; in your own room or hub, also one person).

**File Share**
- *Send files*: drop files or folders in, press **Start sharing**, then **Copy code**.
  Everyone who connects is listed by name, each with **Direct** or **Relay**.
  Files stay in the share after someone downloads them, so anyone with the code can
  get them again. Remove one yourself with its **×**.
  Both sides show a live progress bar with percentage, speed, ETA, stream count,
  and a **Cancel** button.
- *Receive files*: paste the code, press **Connect**, then download what you want.
  Files go to your Downloads folder unless you pick another one (remembered across
  restarts; folders keep their layout inside it). Larger files download over multiple
  parallel encrypted TCP connections (up to 8, configurable in Settings → **Downloads**),
  checking every chunk's SHA-256 as it arrives. If the connection drops, downloads keep
  their partial data (`name.<id>.part` + chunk bitmap) and keep retrying automatically
  until either user cancels (or until the optional time limit in Settings → **Downloads**).
  Finished files stay in the list, marked **Downloaded**, so you can download them again
  (as a new copy). The **Downloaded** strip below has **Show in folder**.

**Port Forward** opens on two choices:

*Game servers*: one click to host or join.
- *Host*: press **Host** next to the game. The port box shows the game's usual
  port in grey (25565 for Minecraft); leave it, or type another. Send your
  friends the code (`kitty:game.minecraft:25565:tc…`).
- *Join*: paste the code and press **Join**. The code says which game and port.
- **Minecraft: Java Edition** shows up like a LAN world. The host opens their
  world to LAN (Esc → Open to LAN, Port Number 25565, Start LAN World), and
  everyone who joined sees it under LAN in Multiplayer and joins from there.
  The host's card says what friends see, or what to fix (such as Minecraft
  having picked a different port). A dedicated server on that port shows up
  the same way, as "*name*'s Minecraft server".
- Terraria/tModLoader (7777), Starbound (21025) and Vintage Story (42420) open
  their port; friends join with the address Portside shows them.

*Manual port forward*: any port by number, for **TCP**, **UDP** or **Both**.
Unreal Engine games use UDP (port 7777 unless changed); web apps mostly use TCP.
- *Open a port*: enter the port your server listens on (e.g. `8080`) and press
  **Open port**. Send your friend the TailCat code (`tc…`) and the port number,
  or tick **Include port numbers** before **Copy code** to put them in the code
  (`kitty:port:8080:tc…`, or `kitty:port.udp:…` and `kitty:port.both:…`): they
  fill in by themselves when your friend joins, and pick TCP, UDP or Both too.
  Everyone who joins is listed under that port by name, each with **Direct** or
  **Relay**.
- *Join a port*: paste the TailCat code, type the port number, pick
  what your friend picked, and press **Connect**. Then connect your game or
  app to `127.0.0.1:<port>`. It says **Connected** once your friend's
  Portside has answered through the tunnel **and said that port is one it
  opened**; until then **Reaching**, and if nothing answers within 30 seconds,
  **Not reached** (check the code, and that they still have the port open; it
  keeps trying). A port number your friend didn't open stops with an error
  ("Port 25566 isn't open on this code") instead of connecting, and nothing
  is left listening for it on your PC. The same goes for a port that's open for
  UDP when you picked TCP (or the other way round), and it says what to pick. Both of you need
  0.21.9 or newer for UDP. Turn on *Share with my network* to let
  a console or another device on your Wi-Fi use it too (only the ports you
  joined; nothing else).
- **Only the ports you open can be reached.** TailCat is given exactly those
  ports (and Portside's own check port, 47474, which answers only its
  check), and it silently drops a connection to any other port. Joining your
  own code on the same PC picks another local port by itself, so the tunnel
  never feeds back into itself.

UDP packets can be up to 1232 bytes. Bigger ones are lost, but Unreal Engine's
are about 1024 by default. Every friend who joins reaches your game from their own local
port, so the game sees them as different players. *Game servers* are all TCP.

**VOIP**
- *Host a room* (you get a single `kitty:voip:` code) or paste a code to *Join a room*.
  You show up under the name you picked when the app opened.
- Rooms use a Discord-style layout with collapsible **Text Channels** (`#general`
  plus host-created channels with topics), **Voice Channels** showing who's in
  each channel (and **LIVE** badges for active screen shares), a bottom-left
  **Voice Connected + User Dock** card, a **Voice & Streams** stage view, and a
  collapsible member list on the right (with a crown on the host).
- **Text chat & file sharing** run over the **official TailCat TCP** tunnel:
  replies with jump-to-message, emoji reactions, inline message editing and
  deleting, pinned messages, typing indicators, cross-channel search, safe
  markdown formatting (`**bold**`, `*italic*`, `~~strike~~`, `` `code` ``,
  fenced code blocks, `@mentions`), and inline image previews with lightbox.
- **Voice & screen share** stay on **UDP** (`kc-voip --udp`) so lost packets
  never stall audio or video. **Join voice** by clicking any voice channel, then
  **Mute** or **Deafen** as needed; click the chevron beside Mute or Deafen (or
  open the **gear** for Voice Settings) to pick your microphone/output device,
  input volume (up to 400%), automatic or manual sensitivity with a live meter,
  noise suppression (RNNoise), and output volume. Voice is 48 kHz Opus at
  64 kbit/s (what Discord uses), with an 80 Hz high-pass and packet-loss
  concealment.
- **Settings → Voice** remembers your mic and speakers (and goes back to them
  when they're plugged in again), has a **mic test** that plays your voice
  back after everything a call does to it, **Voice activity** or **Push to
  talk** with a release delay, **auto-ducking** (a watched stream's sound
  dips while anyone talks), and sounds for mute and deafen.
- **Settings → Keybinds**: push to talk, toggle mute and toggle deafen from
  any app, on any key or mouse button 3–5 (with modifiers). Portside only
  listens for them (a low-level hook on Windows, a listen-only event tap on
  macOS that asks for Input Monitoring), never blocks a key, ignores keys
  typed by remote control, and watches nothing while no keybind is set.
- **Settings → Notifications**: a desktop notification when someone
  @mentions you, replies to you, pings @everyone or sends you a DM, while
  Portside is in the background or you're in another channel. Rooms are
  end-to-end encrypted, so your own Portside decides after opening the
  message; by default the notification says who and where, not what (the OS
  keeps notifications outside Portside's encryption).
- When the host ends the room, everyone sees it closed.
- **End-to-end encrypted**: everything said in a room (chat, files, photos,
  voice, screen video and sound, stream thumbnails and labels) is sealed by
  the person who sends it and opened only by the people in the room. The
  host's PC passes it along without being able to read, hear or watch it.
  Keys are agreed between each pair of people with a post-quantum hybrid
  handshake (X25519 plus ML-KEM-768, like TailCat's `--hybrid`), and the
  room and voice keys are only ever sent sealed with those. The room key
  changes when someone leaves; the voice key changes whenever anyone joins or
  leaves your voice channel. Rooms look and work the same: channels, voice
  channels and hopping between them are unchanged. What the host still sees
  is what it needs to run the room: names, channel names, who is in which
  voice channel and when they talk, reactions and pins, and that a file was
  sent (its type and roughly its size, not its name or contents).
- **Profile pictures**: click your name at the top right and **Choose** a
  picture. It's cropped to a small square and sent to each person in the
  room sealed to them alone (like a DM), so the host can't see it. Others'
  pictures show beside their name in the member list, voice channels, chat
  and stream tiles.
- **Direct messages**: right-click someone (or press 💬 beside them) and
  **Message**. Only the two of you can read a DM. **Safety code** shows 60
  digits you can compare with theirs (out loud in voice, say): if they match,
  nobody is in the middle. The code is new each time either of you joins.
- **Disappearing messages**: the host can set a timer on a text channel
  (30 seconds, 5 minutes, 1 hour, 1 day or 1 week), and either person can set
  one on a DM. New messages, and their files, are then deleted for everyone
  when the time is up; each shows ⏱ and how long it has left.
- Everyone in a room needs Portside 0.20.6 or later (room protocol v6, for
  end-to-end encryption); older versions are told to update.
- **Temporary or Saved** (0.20.8): when you make a room, pick **Temporary**
  (the default: everything stays in memory and is gone when the room ends;
  nothing is written to disk) or **Saved**. Saved asks which of your saved
  hubs it belongs to, and a password. The room lasts as long as that hub
  does, and shows up under **Saved rooms** on the VOIP page, where **Open**
  asks for its password and opens it again: if someone in the hub already
  has it open you join them, otherwise you host it. Any password is allowed;
  one under 8 characters, or only digits, is marked **Weak password**.
  - **Finding an open copy**: everyone who saved a hub has their own fixed
    address for hosting its saved rooms (a TailCat key made once, like their
    hub code), kept in the hub's address book. **Open** checks live hub
    offers and everyone's address at once: the moment an open copy is found,
    it is shown with **Join** while any remaining addresses finish scanning
    (so duplicate copies can't be opened). Only when every check finishes
    with nobody hosting does your own copy open.
  - **Two copies open at once join up by themselves.** While you host a saved
    room, Portside watches hub offers and looks now and then for another open
    copy. The copy at the lower address stays (the same answer on both sides,
    whoever is in which). The other host tells everyone in their copy where
    to go and they all move across, back into the voice channel of the same
    name, still muted or deafened. If anyone is talking in voice, the move
    waits for a quiet moment (30 seconds with nobody talking, at most 10
    minutes) and shows a banner, with **Move now** for that host. Screen
    shares stop in a move and have to be started again. Channels made in the
    copy that moved, while the two were apart, are added to the other.
  - **The host leaves or drops**: when the host leaves a saved room with
    others in it, hosting cleanly hands over to the lowest-numbered eligible
    hub member (and on an unexpected drop, eligible members follow the same
    order — even if they haven't unlocked history yet), so the room keeps
    going. Only the host lists a saved room in the hub, so someone who joined
    it never looks like a second copy.
  - **People list**: **Connecting** shows people still setting up keys or
    their connection (after 45 seconds it says *Having trouble connecting*).
    Everyone shows **Direct** or **Relay** with their ping, as each person's
    app reports it (never an IP address). **Offline** lists hub members who
    have been in the room, with *Last seen*: saved rooms remember this,
    sealed in your copy and merged with the others' copies (latest wins);
    temporary rooms remember it only while they're open.
  - Joining a room gives up after 45 seconds with **Try again**, instead of
    saying Connecting forever.
  - **Everyone keeps their own copy, with their own password.** When you
    join a saved room in one of your hubs, Portside checks whether you kept
    it before: if so it asks for your password, if not it asks you to set
    one (or **Not now**). The people there send you what you missed, and
    you send them what they missed, so everyone ends up with the same
    history. Only people in the hub's address book get or give history.
  - **Each saved message is one record**: its id,
    channel, the time in UTC (shown in your own time zone), the author's
    name and key, the text, and any reply, file kind, edit, pin or delete.
    Each record is sealed on its own and added to the log, so copies merge
    message by message and a crash can't lose the rest. Saved and live
    messages show as one conversation, grouped by person.
  - **Keys travel in the room** (0.21.1): people in a saved room who are in
    its hub pass each other their address book entries (with their signing
    keys) over the encrypted room connection, so everyone's messages are
    kept even if you haven't been in the hub together since someone joined
    it. Only people already in your copy of the book are added this way.
    Messages waiting for someone's key are held, also through a move to
    another copy, and kept once it arrives. The channel says whose messages
    aren't being kept yet, and why.
  - **Guests** (0.21.1): someone in a saved room who isn't in its hub has no
    key of their own. What they write is kept on the PCs of hub members who
    saw it, marked *Guest*, signed by whoever kept it, under the same id on
    every copy. Nothing is kept on the guest's own PC.
  - **Forgot password**: type a new one instead. Your old copy is deleted
    and filled in again from the others (when you're reopening it yourself,
    the chat starts again and fills in when they join).
  - On disk, `voip/rooms/<room id>/` holds `room.json` and `log.bin`. Only
    the room's id, hub and name are readable; everything else (channels,
    every message, edit, pin and delete) is sealed with AES-256-GCM under
    the room's own random key, and that key is sealed with one made from
    your password by Argon2id (256 MiB, 3 passes). Portside uses audited
    libraries for both (RustCrypto `aes-gcm` and `argon2`); tests check them
    against the official NIST and RFC test vectors and check that nothing
    readable is ever written. The key is only in memory while you're in
    the room.
  - Every saved message is signed by its author (Ed25519, one key per person
    per hub, published in the hub's address book), so nobody can slip a fake
    or edited message into someone else's copy. Edits by the author, pins,
    and deletes by the author or the room's owner merge the same way. (A
    guest's message can be deleted by anyone who kept it, when the guest or
    the host deletes it in the room; guests' edits aren't saved.)
  - Files, photos and videos are never saved: they show as *Old photo no
    longer available* (or video, file). Messages in channels with a
    disappearing timer, and DMs, aren't saved at all. Reactions aren't saved.
  - When a hub is deleted or expires, its saved rooms go too (if you're in
    one of them at the time, once you leave).
  - The host still sees what it sees in any room, plus that a room is saved
    and when sealed history blobs pass between two people (not what's in
    them). Saved rooms need Portside 0.20.9 for everyone involved (room
    protocol v7; 0.20.8 is told to update, temporary rooms still take it);
    0.20.7's saved history (one password for everything) is cleared on
    update.
- **Share screen**: pick a whole **screen** or one **window** (a game, a
  browser...). A window keeps streaming when other windows cover it; when it's
  minimized, Windows and macOS stop drawing it, so viewers keep the last
  picture (labelled "minimized") until it's back. Portside's own window is left
  out of a screen share. Pick the **sound** too: none, only that window's app,
  or everything the computer plays except Portside (so nobody hears the room's
  voices come back). Viewers get a volume slider for it, and hear it even when
  they're not in voice. Portside captures and encodes all this itself with
  what comes with the system: Windows Graphics Capture, a hardware H.264
  encoder through Media Foundation (NVIDIA, AMD or Intel; Microsoft's software
  one otherwise) and WASAPI process loopback (Windows 10 2004+ for sound); on a
  Mac, ScreenCaptureKit and VideoToolbox. **Use the basic picker** (Windows)
  falls back to the web view's own screen picker.
  Then pick a resolution (it starts at the screen's or window's own, e.g.
  2560×1440, with 1440p/1080p/720p/480p below it) and a frame rate (15, 30 or
  60; 30 by default) and a quality: **Text and detail** (about three times
  the bitrate, tuned for sharp edges, for code and documents), **Balanced**,
  **Smooth motion** (games, video) or **Data saver**. Then **Go live**. Others press **Watch** (or **LIVE** in the sidebar), and **Full screen** (or double-click
  the picture; Esc to leave).
  Like Discord, it's encoded as H.264 on your GPU where available (VP8
  otherwise), at roughly 2.5 Mbit/s for 720p30 and 4.5 Mbit/s for 1080p30, with
  a key frame every 2 seconds, so new viewers and dropped frames recover quickly.
  **One slow viewer doesn't lower the picture for everyone.** Where the
  encoder can, frames come in three frame-rate layers ("layered" in your
  stats). A viewer whose connection can't keep up, such as one on a relay or
  a VPN, is sent fewer frames (15 instead of 30 a second, then 7.5, then key
  frames only) at the same sharpness, and goes back up a step after a few
  good seconds, while everyone else keeps the full stream. Only if even the
  viewer doing best falls behind (your own connection, or the host's, which
  everyone shares) is the bitrate lowered, down to a fifth of the chosen
  quality, until it can keep up; the stats say so while it's lowered.
- **Actions under a stream you watch**: an arrow at the bottom of the
  picture opens and closes a small tray (it remembers which you like).
  - **Remote control**, for tech support: press it and Portside shows you a
    random 4-digit code. The person sharing hears a sound and gets a box
    asking for it (also in Portside's window): read it out, they type it, and
    your mouse and keyboard over their picture now move, click, scroll and
    type on their computer. Clicks and keys go the moment you press them.
    Their screen's edges glow blue (at 60%, so they still see everything; a
    still glow in thin strips along the edges, so it never sits over what
    they click and doesn't slow the computer) with "*you* are controlling your computer · Press
    Ctrl + C to stop" and a Stop button; you see none of that, as it's
    Portside's own window and those are left out of shares. It ends when
    they press the stop keys on their own keyboard (Ctrl + C unless changed
    in **Settings → Remote control**: any one to four keys, such as
    Ctrl + Shift + Y), click Stop, stop sharing, either of you leaves, or
    nothing is heard from you for 5 seconds. The stop keys work on the
    first press: clicks and keys stop going in that instant, even if the
    computer is busy. Keys Portside types for you
    never count as the stop keys, so your own Ctrl + C is just a copy.
    Safety: nothing starts without the code being typed on their side (the
    request carries only a salted hash of it; 3 wrong tries or 60 seconds
    end it, then that person waits 30 seconds to ask again); every request,
    click and key is sealed with the two people's pair key, so the host can't
    read, fake or replay them; only a whole-screen share made with Portside's
    own picker can be controlled, and the pointer can't leave that screen.
    Settings can turn requests off. Windows doesn't let any app click on an
    administrator's window or a UAC prompt, or send Ctrl + Alt + Del; macOS
    asks once for the Accessibility permission. Needs 0.21.2 or newer for the
    host and both of you.
  - **Swap Folder**: a temporary folder for the two of you, for moving files
    over. It's held in memory on your PC (up to 2 GB, or half the memory
    free; nothing written to disk), or, with **Keep Swap Folders on disk**,
    in Portside's own folder. It's a Mounts share whose code goes sealed to
    that one person only; they're asked first, and then it opens as a drive
    on both computers. **Close and delete**, either of you leaving, or the
    room ending deletes it all.
- **Attach files** in chat with the **+** button, or drop them on the room,
  sent over the official TailCat TCP tunnel. Only **photos** (PNG, JPEG, GIF,
  WebP, BMP, AVIF, ICO) and **videos** (MP4, MOV, WebM, OGV) up to 250 MB go to
  the host, which keeps them in memory (up to 1 GB per room), never on disk,
  and only ever sealed: the host can't open them.
  Photos up to 25 MB show in chat straight away; bigger photos have **Show**,
  and videos have **Play** to watch them right in chat. Either way they're
  fetched into memory only. Every other file, and any photo or video over
  250 MB, stays on the sender's PC: chat shows only its name and size, and it's
  streamed through the room only when someone clicks **Download** (so the
  sender has to stay in the room). A download cut off by a dropped
  connection keeps its part (`name.<id>.kcpart`) and carries on from the last
  whole block, by itself once you're back in the room. Downloading to your Downloads folder is the
  only time a file is written to disk. Attachments live only as long as the
  room.
- **Right-click someone** for their volume (0–400%) and **Mute for me**. These
  only change what you hear, and are remembered by name.
- The **host** can also add/edit/remove text and voice channels, rename the
  room, **Mute for everyone** (their voice stops reaching anyone, they're told,
  and the chat says so for everyone), and **Disconnect from room**.

**Mounts**: share a folder that friends open like a drive.
- *Share*: **Choose folder**, then tick **Let them add, change and delete files
  and folders** if they may (off, they can only open and copy files), and
  **Start sharing**. Send the code (`kitty:mount:…`). Several folders can be
  shared at once, each with its own code. Only the folder you chose, and
  what's in it, can be reached: links in it that lead elsewhere aren't
  followed.
- *Open*: paste the code and press **Connect**. Then **Map as drive** (Windows:
  a drive letter in Explorer) or **Mount** (Mac: in Finder's sidebar), or
  **Browse here** to look through it and download (or upload, if allowed)
  inside Portside. **Disconnect** unmounts it first.
- Windows opens files up to 50 MB from a drive like this, unless that's
  raised: **Allow big files** does that (to 4 GB, Windows' most; it asks for
  an administrator's OK). Bigger files: download them from **Browse here**.
  Windows opens a file by fetching all of it first, so a big video takes a
  while; documents and photos open quickly. Microsoft has said this part of
  Windows (its WebDAV client) is deprecated, though it's still in Windows 10
  and 11; Browse here works either way. Macs have neither limit.
- It's as fast as File Share over the same connection: on Direct, mostly the
  host's upload speed; on Relay, much slower.

**Connection status.** Everything you're connected to shows **Direct** (peer to
peer) or **Relay** (through a TailCat relay, still end-to-end encrypted) with
the round-trip time, and the name of whoever you joined. When you're the one
sharing (a file share, a port or a room), everyone connected is listed with
their own.

**Stuck on Relay?**
- **Retry direct** shows next to anything on a relay, in File Share and Port
  Forward. On your own connection it reconnects your end of the tunnel, which
  tries for a direct path from scratch. Whatever goes through it drops for a
  moment, so it's hidden while you're downloading. Next to someone connected
  to you, it asks their Portside to do the same at its next check (every
  10 seconds while on a relay).
- **Network permission** (bottom bar): if Windows' "allow on your network?"
  question for TailCat was cancelled or missed, Windows blocks direct
  connections and never asks again by itself. This makes Windows forget its
  answer for Portside, and for any TailCat programs older versions left behind (after an administrator's
  OK), so it asks again when you reconnect. Press **Allow**. Portside checks every 30 seconds through the tunnel,
and when the other side stops sharing, closes the port or ends the room, your
side disconnects by itself and says so. Downloads show their speed.

**Game API** (on by default; turn it off in Settings): games you make can use
Portside, like Discord's game SDK. A game on the same PC connects to
`127.0.0.1` (ports 47800 to 47809; never reachable from the network) and
Portside asks you whether to allow it, showing its program file. Once allowed,
it can see the hub you're in and who's in it, your voice channel and who's
talking, show "Playing *your game*" next to your name, send messages to the
same game on friends' PCs, and **host or join multiplayer sessions over UDP or
TCP**: each session gets its own encrypted tunnel (`kc-voip`'s, the UDP copy
of TailCat, the same as voice), whose address only goes to the people in your hub. The game only
ever talks to 127.0.0.1. See [docs/game-api.md](docs/game-api.md) and the
example client in `examples/game-api/`.

File codes look like `kitty:file:51234:tc…`, room codes `kitty:voip:50211:tc…`,
hub codes `kitty:hub:50400:tc…`, and port codes are a plain TailCat address
(`tc…`). A code is a secret: anyone who has it can connect while that share is
on (invites through a hub travel inside its encrypted tunnel, not through
Discord). Stopping a
share kills its code for good, and the next start gets a new one.

## Portable

- **TailCat 0.8.0 runs in-process** through a single C-shared Go library
  (`portside_net.dll` on Windows, `libportside_net.dylib` on macOS) built from
  `voip-helper/` (`github.com/tailscale/tailcat`), instead of extracting and
  spawning external `tailcat.exe` and `kc-voip.exe` subprocesses at runtime:
  - **Everything TCP and UDP** (the Hub, File Share, Port Forward, Mounts, VOIP
    text chat/files, VOIP voice/screen share over `--udp`, and Game API
    sessions) runs inside the Portside process through `portside_net`.
  - Every server and client still listens only on loopback (`127.0.0.1` /
    `::1`), enforces a non-zero WireGuard pre-shared key, and enforces
    TailCat's hybrid post-quantum (`ML-KEM-768`) handshake at both ends. Codes
    without the pre-shared key or hybrid handshake are rejected with a clear
    message.
  - `build.rs` embeds the library's SHA-256 (`PORTSIDE_NET_SHA256`) at
    compile time, and Portside verifies it before loading the library: on
    Windows `portside_net.dll` beside `KittyConnect.exe`, on macOS the
    universal `libportside_net.dylib` in `Contents/Frameworks/` (signed when
    it's built and bundled unchanged). Release builds only look beside the
    app, never in the folder they were built in, and always use Tailscale's
    own relay map (`TAILCAT_DERPMAP_URL` only works in the encryption check's
    test build). Any legacy `data\bin\` executables or `data\run\*.pids` files
    from older versions are cleaned up at startup.
- Both reach TailCat's relays through a proxy when one is set (`HTTPS_PROXY`
  or `ALL_PROXY`, or Windows' own proxy settings), as TailCat does since 0.8.0,
  so they work behind a proxy too. The proxy only sees the relay connection,
  and everything in it is WireGuard-encrypted.
- TailCat relay cache files stay inside `data\tailcat-cache\`, and WebView2
  profile data lives in `data\webview\`, so nothing is written into your
  user profile. Because tunnels run inside the Portside process, every listener
  and WireGuard peer exits immediately when Portside closes.
- **On a Mac**, the data folder is `KittyConnectData` beside `KittyConnect.app`
  (writing inside the app would break its signature), or wherever the Launcher
  says. When there's nowhere writable beside it, such as when macOS runs an app
  opened straight from Downloads from a read-only copy, it's
  `~/Library/Application Support/KittyConnect`.
- **Crash log** (0.20.9): if Portside hits an internal error, it writes
  `crash.log` in the data folder (version, OS, the error and where in the
  code it happened) and shows it at the next start, with **Copy** so you
  can send it. Crashes the operating system ends outright
  (such as macOS's own crash reports) aren't caught this way.

It needs the Microsoft Edge WebView2 runtime, which comes with Windows 11 and
most Windows 10 installs. For machines without it, drop a fixed-version
runtime into a `WebView2\` folder beside the exe.

## How it works

- **Port Forward**: the host runs `tailcat serve <ports>,47474` (the beacon,
  below), and the joiner runs `tailcat forward <addr> <local>:<remote>…`.
  UDP ports go through the same tunnel, carried the way voice is: a lost packet
  is just lost, and nothing waits for it. The beacon stays TCP.
  TailCat admits only the listed ports (its packet filter drops anything
  else, with no reply) and hands each to `localhost:<port>`. Until it has
  passed, the joiner's check carries the port numbers it typed, and the host
  answers `open` only if that code opened every one of them (for what the
  joiner picked: TCP, UDP or both), else `wrong`,
  and the joiner stops. The host answers for the ports asked and nothing
  else, at most 10 times in 20 seconds per code, so the code itself never says
  which ports it opened, and they can't be guessed through it.
- **Hub**: the host runs a small server on `127.0.0.1` and `::1`, served with
  the official `tailcat serve --hybrid --key=new <port>` (one port, nothing
  else; `--hybrid` is TailCat's hybrid post-quantum handshake, ML-KEM-768
  alongside WireGuard's, and its addresses carry a 16-byte pre-shared key);
  members join with the official `tailcat forward`, and the host connects
  directly with a secret only its Portside has (32 bytes from the OS's
  secure random source), which is what makes it the host. One JSON line per
  message: hello and welcome, the member list (name, host, direct or relay),
  path updates, invites, remove, and a ping every 5 seconds (25 seconds of
  silence means the other end is gone; older versions ping every 15). An invite
  carries a code, which the hub checks is one it can invite to (a room, file
  share, ports with their numbers, game server or folder) and writes out clean
  before passing it on only to the people it's for, at most 12 a minute from
  each person. The person invited checks it again, and nothing is joined
  until they press Join. A hub holds 32 people.
- **Saved hubs**: each person who saves one has their own key for it, made
  with the official `tailcat genkey --fixed-region` (with TailCat's
  pre-shared key, and the relay region fixed into it, so the code is the same
  every time it's served) and kept, with the hub's name, id, expiry, a fixed
  local port (the code names it) and the address book, in
  `hubs/<id>/` in the data folder. It's served with `--hybrid` too, and its
  code is that key's hybrid address, which KittyConnect works out from the
  address `genkey` prints (the first 16 bytes of its pre-shared key, and
  TailCat's hybrid flag), so it's known before the hub first opens; if
  TailCat ever serves it at another, TailCat's wins and the book moves to
  it. Every hub code that's loaded or comes in is turned into its hybrid
  form the same way, which is exactly what its owner's 0.18 serves with
  the same key, so hubs saved before 0.18 and their address books move
  over by themselves on each PC, keys, names and times kept, with nobody
  online. A friend's copy gets the time left, not a
  date, so a wrong clock can't stretch it. The address book (everyone's code)
  goes round inside the hub's tunnel. It's versioned: every entry (saved, or
  renamed) and every deletion has a time, and copies merge code by code,
  newest wins, a deletion winning a tie; a time more than a day ahead is
  taken as a day ahead, so a wrong clock can't win for good. A peek (Scan)
  carries a saved hub's book too, so scanning catches you up even without
  joining, and anyone new in it is scanned as well. **Scan** starts a TailCat to each code
  in it for a moment (a few at a time) and asks `{"op":"peek"}`, again until
  20 seconds are up (TailCat closes the connection if its first reach for the
  other end fails): an open copy answers with the hub's id (only the same hub
  counts), its name, whose copy it is and how many are in it. Each answer
  shows as it comes; once you join or open a hub (or press Cancel), the
  looks still going end and their TailCats close. Each look that reaches an
  open copy adds a client to that copy's TailCat, in memory only, until it
  closes (TailCat never forgets one; each look's key is new and kept
  nowhere), so the only automatic looks are the host's, for another open
  copy: 10, 20 and 40 seconds after opening (or after everyone else left),
  then every minute, and only at codes that aren't in the hub with it (a
  look at a copy that isn't open adds nothing anywhere; roughly 10 to 20 KB
  each). Such a look says where it's open itself (`openAt`), so the copy it
  finds looks back at once (at most every 30 seconds), checking for itself.
  Protocol version 3: everyone in a hub needs Portside 0.18 or newer (a
  hub on another version answers `{"op":"old","v":…}`, and the app says
  which side needs updating). Joining refuses a hub code that isn't
  hybrid, saying it's from an older Portside.
- **Files**: the sharer runs a small file server on `127.0.0.1` and exposes
  only that port with `tailcat serve`. The receiver forwards a local port to it
  and requests files by id. Only files you added can be fetched. Received names
  are cleaned so they can't escape the save folder.
- **VOIP**: the host splits TCP and UDP onto two dedicated tunnels while
  sharing a single `kitty:voip:` room code:
  - **TCP (official TailCat)** — the host listens on `127.0.0.1` and `::1`,
    exposed with the official `tailcat serve --hybrid --psk=true <port>`, and
    members connect via `tailcat forward` (the host over loopback). One TCP
    connection carries names, text channels, chat messages (replies, reactions,
    edits, deletes, pins, typing indicators), presence, voice channel state,
    host controls and the 30-second health check; a second TCP connection
    carries file attachments so downloads never queue behind chat.
  - **UDP (`kc-voip --udp`)** — the host binds a separate UDP socket on
    `127.0.0.1`, exposed with `kc-voip serve --udp <udp_port>` (which admits
    UDP only). Its hybrid address is announced to authenticated members inside
    the encrypted official TailCat TCP tunnel (`welcome["media"]` and
    `{"t":"media"}`), and joiners automatically start
    `kc-voip forward --udp`. UDP carries voice, screen video, screen share
    audio, NACKs and bitrate reports. TCP delivers in order, so one lost packet
    holds up everything behind it until it's resent; over UDP a lost packet
    costs only itself. There is no TCP fallback for voice or video; if the UDP
    tunnel fails or reconnects, the voice dock says so while text chat and file
    sharing over official TailCat keep working.
  - Each member registers their UDP socket with the room using a key from
    their welcome message, and keeps it registered every 5 seconds (which also
    keeps the tunnel's UDP flow open). The room ignores UDP from anywhere else.
  - A share's sound is stereo 48 kHz Opus at 128 kbit/s, 20 ms a packet
    (`SHARE AUDIO`, from 0.14), sent by the capture thread on the member's
    room socket like everything else, and relayed by the room only to the
    members watching that share (not to anyone deafened). Watchers play it on
    its own output stream with its own volume.
  - Adaptive bitrate: watchers' reports set the sharer's bitrate (the native
    encoder follows at once), and when it has to fall below half of what the
    quality asks for, the frame rate halves (a quarter below a quarter), so
    each frame keeps enough bits to stay sharp.
  - Voice (48 kHz Opus, 64 kbit/s per speaker, sent only while you talk) is
    relayed by the room, not mixed; each member mixes what they hear. A short
    jitter buffer puts packets back in order, and a lost one is rebuilt from
    the next packet's FEC copy or concealed.
  - Screen video (H.264 from the app's own encoder; WebCodecs in the page for
    the basic picker) is cut into pieces that fit
    TailCat's 1232-byte UDP limit and paced out at about 2.5 times the
    bitrate, so a big key frame never goes in one burst, and voice is always
    sent ahead of video. It goes only to members watching that share. The room
    keeps the last second of each share; a watcher asks again for missing
    pieces, and if a frame still isn't whole in time (about a third of a
    second), skips to the next key frame and asks for one, so the picture
    stays live instead of freezing. Each watcher reports its loss and delay
    once a second.
  - Frame-rate layers: the sharer's encoder makes L1T3 (on the graphics card
    where it can; in software up to 1080p30; otherwise none). Each frame says
    its layer and which frame it builds on, in spare bits of its flags byte,
    so older versions read it as before. For each watcher that understands
    layers, the room sends only the layers they keep up with: down a layer
    after two seconds of delay past 400 ms (or loss past 25%; scattered loss is
    made good by asking again), up one after four good seconds, and only at
    a frame where nothing sent afterwards builds on a frame they didn't get.
    A watcher shows each frame whose base it has; a lost top-layer frame
    costs only itself, a lost base-layer one is asked for again. The
    sharer's bitrate follows the watcher doing best.
- **Minecraft LAN worlds**: Minecraft announces a LAN world with a UDP message
  on port 4445 every 1.5 seconds (`[MOTD]name[/MOTD][AD]port[/AD]`). The host's
  Portside listens on 4445 (sharing it with Minecraft) for messages from
  this PC's own addresses only. Joiners ask the host's beacon every 3 seconds,
  through the tunnel, which worlds are open on the port they joined, and send
  the same message to their own Minecraft on `127.0.0.1:4445`, pointing at the
  local end of the tunnel (and to the LAN group, but only out of loopback with
  a TTL of 0, so it can't leave the PC; if the system won't allow that, only
  `127.0.0.1`). Nothing about it leaves either PC except through the tunnel.
- **Mounts**: the host runs a WebDAV server (the `dav-server` crate) on
  `127.0.0.1` for the shared folder, and `tailcat serve`s that port beside the
  beacon. WebDAV is what Windows ("Map network drive", `net use`) and macOS
  ("Connect to Server", `mount volume`) speak without installing anything.
  Read only allows only reading methods; read and write adds the rest, with
  real locks (Finder and Office lock before writing, so two people can't
  overwrite each other). Every path is checked to stay inside the folder,
  links included, so nothing outside it can be read, listed or written. The
  built-in browser uses two endpoints of its own on the same server
  (`/.kittyconnect/info` and `/list`). Mounts are undone before the tunnel
  closes, and any a crash left behind are undone at the next start.
- The UI is served from `kc://localhost` (WebView2 loads it as
  `https://kc.localhost`, a secure origin, which screen capture and WebCodecs
  need). Nothing is fetched from the network; the page and image previews come
  from inside the app.
- **Every byte between peers goes through the WireGuard-encrypted TailCat
  tunnel** (Noise IK, ChaCha20-Poly1305), with a new key and a WireGuard
  pre-shared key for every share, port, room and hub. Both ends insist on
  the pre-shared key: the official TailCat is told `--psk=true` when it
  serves (so a saved hub key without one stops it rather than quietly
  serving without), and KittyConnect and `kc-voip` refuse to join a code
  whose address has none, which TailCat itself would still accept from its
  0.5.0 and earlier. File shares, ports and mounts (like rooms and game
  sessions) also use TailCat's hybrid post-quantum handshake (ML-KEM-768
  beside X25519, the official TailCat's `--hybrid`), so traffic recorded
  today stays private even from a future quantum computer; joining a code
  without it is refused with a note to ask for a new one. TailCat relays only
  ever see ciphertext. On top of that, rooms are end-to-end encrypted between
  their members (see VOIP above), so not even the host's PC can read them. Portside's own servers listen only on `127.0.0.1`
  (and `::1`, at the same port, since TailCat tries that first: no other
  program can sit there and get your friends' connections). The exceptions
  are *Share with my network* on a joined port, which lets devices on your
  own LAN reach the ports you joined (and only those) on your PC, and
  Minecraft's LAN announcements, which the host listens for on UDP 4445 and
  takes only from this PC's own addresses.
- **Direct or relay**: TailCat runs with `--verbose`, and its
  `magicsock … now using <ip:port>` line marks the switch to a direct path. The
  30-second check is a ping through the tunnel itself: to the file server, to
  the room, or for ports to a small beacon (`127.0.0.1:47474`) the host serves
  in the same tunnel. Portside doesn't use `tailcat ping`, because each
  run adds a new client to the host that's never removed.
- **Who's connected**: only the joining side can tell whether its own tunnel
  went direct, so each joiner reports it, with its name, a random id for that
  connection and its last round-trip time, in that check
  (`{"op":"ping","peer":…,"name":…,"path":…}`), and again at once when its
  path or name changes. The host answers with its own name, and lists
  everyone it has heard from in the last 75 seconds; disconnecting says
  goodbye so you drop off at once. A port host's open ports share the one
  beacon, so the check also names the code it joined. Versions before 0.7
  send a bare ping: they still connect, but aren't listed.

## Build

```
powershell -ExecutionPolicy Bypass -File build.ps1
```

It needs [Rust](https://rustup.rs), [Go](https://go.dev/dl/), and MinGW-w64 `gcc`.
It builds `vendor\portside_net.dll` (and collects the licenses of everything in
it) from `voip-helper\` with `tools\build-tailcat-lib.ps1`, compiles
`KittyConnect.exe`, then builds `dist\KittyConnect\` (including
`portside_net.dll`) and `dist\KittyConnect-windows-x64.zip`. `cargo test` runs
the unit tests; `go test ./...` in `voip-helper\` runs the Go library tests,
including a real tunnel through a local relay.

**macOS**: `./build-macos.sh` (this Mac's chip) or `./build-macos.sh
universal` (Apple Silicon and Intel in one app). It needs Rust, Go and Xcode's
command line tools (`xcode-select --install`). It builds universal
`libportside_net.dylib` from source with `tools/build-tailcat-macos.sh`, builds
the app, and assembles `dist/KittyConnect/` (`KittyConnect.app`,
`Start KittyConnect.command`, `licenses`) with `dist/KittyConnect-macos.zip` and
a `.dmg`. The Mac icon is `assets/KittyConnect.icns`, drawn by `tools/make-icns.py`
(the same cat as `src/icon.rs`).

To move to a newer TailCat, update `VERSION` in `src\tailcat.rs` and run
`go get github.com/tailscale/tailcat@v<version>` then `go mod tidy` in
`voip-helper\`. The build scripts refuse to run if the two disagree.

### Encryption check

`tools/encryption-check/run.sh` (Linux, as root) runs two copies of the app, a
host and a friend, through real tunnels: the Hub, File Share, Port Forward (and
a wrong port), Mounts, a VOIP room (chat, an attachment, voice, screen video
and its sound) and a game API session (UDP, TCP, a message and an activity
through the hub). It
also opens a Minecraft port, announces a LAN world on the host and waits for
it to reach the friend's Minecraft. It uses the app's own code for each
(`src/e2e.rs`) and sends random markers through all of it, while every
packet on the machine is captured. It passes only if no marker and no code
ever appears in network traffic or through the relay,
or in any other packet that isn't between two loopback addresses (or
multicast held to this PC: loopback interface, TTL 0); if every packet there is WireGuard, TailCat's encrypted path
finding, STUN or TailCat's public-key introduction ("meow"); and if the
WireGuard payload is indistinguishable from random. It runs once going
direct and once forced through the relay. The relay is a local one
(Tailscale's own relay server code) speaking plain HTTP instead of TLS, so
the capture sees exactly what a relay operator would.

## Releases and the Launcher

Portside is listed in the Javacrafter Launcher, which installs and updates
it. To publish a version:

1. Bump `version` in `Cargo.toml` (e.g. `0.1.1`) and open/merge a PR to `main`
   (or tag that commit `v0.1.1`).

[`.github/workflows/release.yml`](.github/workflows/release.yml) then builds
both on GitHub, attaches `KittyConnect-windows-x64.zip` and
`KittyConnect-macos.zip` (each with a SHA-256 manifest of every file) and
`Portside-macos.dmg` to the release, and updates `update.json` and
`update-macos.json` on the `updates` branch, which is where the Launcher looks
for new versions. [`check.yml`](.github/workflows/check.yml) builds and tests
both on every push/PR, and keeps test artifacts as downloads. A version listed
in [`.github/windows-only-versions`](.github/windows-only-versions) is built and
released for Windows alone, and Macs stay on the last version that had a Mac
build.

TailCat is © Tailscale Inc & contributors, BSD 3-Clause.
The licenses of everything compiled into `portside_net` (TailCat, Tailscale,
WireGuard, gVisor, Go and the rest) ship in `licenses\portside-net\`.
