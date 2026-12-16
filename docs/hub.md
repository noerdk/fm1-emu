# The Firmware Hub client

The picker's HUB tab lists the FM-1 firmwares on [The Firmware Hub](https://thefirmwarehub.com)
and downloads them into the LOCAL folder. The client is the `hub` module in
`crates/fm1-brick/src/main.rs`. How to use the tab: [controls.md](controls.md#hub).

The hub publishes rules for apps and tools under "For app and tool makers" in its knowledge base
(<https://thefirmwarehub.com/kb/>). This page says how the client keeps them.

## What is requested, and from where

| What | From | When |
|---|---|---|
| The firmware list, `catalog.json` | the hub (`https://thefirmwarehub.com/catalog.json`) | at most once a day (below) |
| A firmware package | the maker's GitHub release | when you choose to download it |
| A card picture | the maker's GitHub repository (`raw.githubusercontent.com/<repo>/HEAD/<image>`) | once per firmware and hub commit, for cards on screen |

Nothing else is requested from the hub. The client does not read the hub's pages or its own card
pictures. It does not read `robots.txt` either; the hub's `robots.txt` (as read in December 2026)
disallows only `/fw/` and `/src/`, and the client requests neither.

All requests run in a `curl` child process (or `wget`, if there is no `curl`) on a thread of their
own, never on the picker's thread. The User-Agent is `fm1-brick-port/0.1`. Nothing else is sent: no
name, no device id, no cookies. Timeouts: 15 s to connect, 600 s for a whole request.

`FM1_HUB_NET=0` turns off all network use; the tab then shows the list kept on the device.
`FM1_HUB_URL` points the list at another address (testing; `file://` works).

## The list: at most once a day

- The list is kept in `fm1/hub/catalog.json`, with the time it was read in
  `fm1/hub/catalog.fetched`.
- At start the port reads only the kept copy.
- The hub is asked again only when you open the HUB tab or press START there, and only if the
  copy is missing or more than 24 hours old. Otherwise the refresh row says when the next read is
  allowed.
- A failed attempt is not repeated within a minute.
- If the clock is set back, the copy counts as fresh until the clock has passed it again.
- Without a connection the tab says OFFLINE and shows the kept list.

The parser is the port's own small JSON reader; the port has no JSON crate.

## Which entries are shown

Only entries whose `devices` include the FM-1 and that have an id, a name, a size and a valid
SHA-256 are kept. A `repo` that is not `owner/name` is cleared. An entry is shown as "not here",
with the reason, when the maker gives it out on their own page only (`linkOnly`), when no open
licence is stated, or when there is no release to download from.

## Downloads

A package comes from its maker's GitHub release, never from the hub. The client tries, in order:

1. the release's direct download address, when the file name is known;
2. GitHub's API, by the asset's id;
3. the release's asset list, taking the `.fwsc` of the listed size.

GitHub's anonymous rate limit is reported with the time to wait.

The download goes to a hidden `.part` file in `fm1/firmware/`. It is renamed to
`<name> <version>.fwsc` only if its size and SHA-256 equal the list's. Otherwise it is deleted and
nothing is kept. Cancelling also keeps nothing.

Other rules:

- **Withdrawn packages.** A package downloaded here whose entry the list no longer has is marked
  WITHDRAWN and is not loaded any more. Deleting it is left to you.
- **Flash chip.** The hub marks some packages as not for FM-1s with the newer flash chip. The port
  is an emulator and never writes to an FM-1, so it shows the hub's warning and nothing more.
- **Your own files.** Packages you copied in yourself are matched to hub entries by SHA-256, only to
  show maker, version and "update available". The client never changes or deletes them.
- **Untested.** Everything from the hub is "untested here" until it has run on the device. If it
  draws nothing and plays nothing for 20 s, it is stopped and marked "does not run"
  (`FM1_WATCHDOG_SECS`).

## Pictures on the cards

- **Source.** The maker's own card picture: the file the maker's `fmhub.json` names, as the hub's
  list carries it, fetched from the maker's repository on GitHub. The hub's copies are never
  requested.
- **When.** Only for cards on the screen or the next row, on at most two worker threads. A card
  that has left the screen for 2 s is not fetched.
- **How often.** Once per firmware and hub commit. The picture is scaled to at most 320 × 320 and
  kept as `fm1/hub/pics/<id>-<sha>.png`; the original is not kept. When the list carries a new
  commit, the new picture is fetched and the old file deleted.
- **Formats.** PNG and JPEG, at most 4 MB, HTTP 200 only. Other formats keep the generated art.
- **Failures.** A picture that cannot be had is not tried again the same day (UTC). Without a
  connection, no picture is tried again that day unless the list is read successfully meanwhile.
- With `FM1_HUB_NET=0` no picture is fetched; pictures already kept are still shown.

## Credit and licence

The hub's list (its selection, checks, identities, chips, loaders and versions) is licensed
CC BY 4.0. The HUB screen shows the credit "Firmware list: The Firmware Hub -
https://thefirmwarehub.com", the licence, and what the port changed: FM-1 entries only, texts cut
to fit. Each row and its details show the firmware's maker and repository.

The makers' texts and pictures belong to the makers. The firmware packages are the makers', under
the licences they state. None of them are in this repository, and pictures are kept only on the
device.
