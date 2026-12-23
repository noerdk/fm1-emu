# Controls

Button names are the ones printed on the Brick. The column right of the LCD always shows what the
buttons do right now. Hold L2 or R2 for 0.4 s without pressing anything else and a big map of that
layer appears over the LCD.

The design follows four rules:

- **One frequent action is one press.** PRESETS, SELECT, the notes, OCT, PLAY and HOME need no
  modifier.
- **L2 is the FM-1's function row, R2 its encoders.** The two modifiers mean the same in every
  firmware. Per-firmware layouts only change what sits under them.
- **A held button keeps the meaning it was pressed with until it is released.** That is what makes
  the FM-1's "hold one button, press another" combinations work.
- **The screen shows what the next press does.**

## The panel (default screen)

By default the screen shows the FM-1's front panel around the LCD, and you play it with a
highlight instead of a button map. Down the left are MASTER, SELECT, PRESETS and ALGORITHM, with
OCT − / + below them. Along the top are KNOB1–4, under them the 12 buttons (FX SEL ENV LFO /
EDIT GLO HOME SAVE / ARP SEQ PLAY REC), and the 27 keys (F3–G5) are along the bottom.

| Brick button | On the panel |
| --- | --- |
| D-pad | move the highlight |
| A | press the highlighted button or key (held while A is held); on a knob, grab it: the D-pad then turns it until A is pressed again |
| B | hold the highlighted button or key down until B is pressed on it again (shown in amber) |
| X / Y | turn the highlighted knob − / + |

Held presses repeat after 0.32 s. Everything else (L1 / R1, START, SELECT, the sticks and the L2 /
R2 layers below) works as without the panel; tapping L2 also lets go of everything held with B.
The port menu's "Screen: PANEL / BIG LCD" row switches to the large LCD with the button map below,
and `FM1_PANEL=0` starts with the large LCD.

## While a firmware runs (big LCD)

Three layers on two shoulder buttons. Nothing held is PLAY.

| Brick button | PLAY (nothing held) | FUNCTION (hold L2) | KNOBS (hold R2) | KEYS (hold L2 + R2) |
| --- | --- | --- | --- | --- |
| D-pad up / down | PRESETS + / − | GLO / SEL | turn the chosen knob + / − | shape − / + |
| D-pad left / right | SELECT − / + | ALGORITHM − / + | ALGORITHM − / + | root − / + (a key) |
| Y | note 1 | EDIT | choose KNOB1 | note 1 |
| X | note 4 | ENV | choose KNOB2 | note 4 |
| B | note 2 | FX | choose KNOB3 | note 2 |
| A | note 3 | LFO | choose KNOB4 | note 3 |
| L1 / R1 | OCT− / OCT+ | ARP / SEQ | MASTER − / + | root − / + (an octave) |
| START | PLAY | REC | PLAY | port menu |
| SELECT | HOME | SAVE | HOME | HOME |
| MENU | port menu | port menu | port menu | port menu |

- The four notes start as C4 E4 G4 C5. Change root and shape in the KEYS layer (shapes: MAJOR,
  MINOR, FIFTHS, ROW).
- D-pad directions repeat while held. PRESETS steps every 120 ms by default and no faster; the
  others speed up the longer you hold.
- **Function buttons stay down while you hold them.** Hold L2, press Y (EDIT), then let L2 go:
  EDIT stays down while you keep Y down, so the face buttons, D-pad and knobs can do what the
  firmware does with EDIT held.
- **Latching.** Press R2 while holding a function button and it stays down after you let go
  (shown in amber). Pressing the same combination again takes over from the latch: the button is
  up when you let go. A tap on
  L2 alone releases every latch. `latch = off` in a layout's `[settings]` turns R2 latching off.
- SELECT does not leave the firmware. Leave with F1 (Brick Pro) or the port menu.

### Brick Pro additions

A standard Brick needs none of these.

| Control | Does |
| --- | --- |
| left stick up/down, left/right | KNOB1, KNOB2 (every layer) |
| right stick up/down, left/right | KNOB3, KNOB4 (every layer) |
| sticks with R2 held | left: PRESETS / MASTER, right: ALGORITHM / SELECT |
| L3 / R3 (press a stick) | SEL / SEQ |
| F1 | back to the firmware picker, saved first |
| F2 | latch the held function button, or release it if it is latched |

A stick turns faster the further it is pushed (about 2 to 40 steps a second). The dead zone is
25 % of the travel (`stick_deadzone` in a layout, 5–80).

### The slider: PLAY or NAVIGATE

On the Brick Pro the slider switches what "nothing held" means. Up is PLAY (the table above).
Down is NAVIGATE, for browsing a firmware's menus. It is PLAY except:

| Button | NAVIGATE |
| --- | --- |
| A | SEL |
| B | HOME |
| X | EDIT |
| Y | SAVE |

A firmware's layout can change its NAVIGATE layer (`[navigate]`, below). On a Brick without the
slider, the port menu's "Mode" row does the same.

### The port menu

MENU, or L2 + R2 + START. While the menu is open no button reaches the firmware. If MENU does not
reach the port, L2 + R2 + START always works.

| Row | Does |
| --- | --- |
| Help: what the buttons do | Every layer on a picture of the Brick; left/right pages through the layers |
| Customize buttons | The layout editor (below) |
| Mode: PLAY / NAVIGATE | What "nothing held" means, until the slider moves |
| Back to the firmwares (saves first) | The picker |
| Quit FM-1 (saves first) | Exit |
| Close | Back to the firmware |

## MIDI

- **A USB MIDI keyboard** plugged into the Brick plays the panel's keys. F3 is MIDI note 53; notes
  outside F3–G5 are moved by octaves. Everything else it sends goes to the firmware's MIDI IN.
  `FM1_MIDI=midi` sends the notes to MIDI IN too.
- **The Brick as a MIDI instrument for a computer.** While FM-1 runs, `FM-1.sh` makes the Brick a
  USB MIDI device. Connected to a computer with a USB-C data cable, it shows up as "FM-1 Brick".
  What a DAW or a keyboard on the computer plays reaches the firmware as a USB MIDI keyboard's
  notes would. The device is removed when FM-1 ends. `FM1_USB_MIDI=0` leaves it off. The
  firmware's MIDI OUT does not go back to the computer: the device model has no MIDI OUT yet.
- **The Brick's sound on the computer.** The same USB device is also an audio input (44.1 kHz,
  16 bit, stereo), so a DAW can record FM-1 over the cable. macOS shows the input as "Capture
  Inactive" (the kernel's default name); Audio MIDI Setup can rename it. The Brick's speaker and
  headphones keep playing. The port copies what it plays into a ring of about 120 ms that a
  thread feeds to `aplay` on the gadget's sound card. When the computer falls behind, the oldest
  samples go, so the emulator never waits. When the computer starts recording, about the first
  second is lost. `FM1_USB_AUDIO=0`: MIDI only.

## Your own layout per firmware

Each firmware can have its own layout that changes only what differs from the default. It is kept
in `fm1/saves/<sha256 of the .fwsc>.controls`, next to the firmware's save.

**In the port:** port menu, Customize buttons.

| Row | Does |
| --- | --- |
| Change a button | Hold L2, R2 or both (or switch to NAVIGATE first) to pick the layer, press the Brick button or move the stick to change, then pick the FM-1 control from the list (A takes it, B goes back) |
| Nothing held means | PLAY or NAVIGATE |
| PRESETS repeat | How fast PRESETS steps while held (default 120 ms) |
| R2 latches held buttons | on / off |
| Stick dead zone | 5–80 % (Pro) |
| Four notes start at | The root and shape you have now become this firmware's start |
| Reset to default | Asks first, then removes the file |
| Done | Back to the port menu |

Every change is saved at once. L2, R2, MENU and L2 + R2 + START cannot be changed. Sticks only take
encoders, MASTER and the knob turn.

**The file** is plain text: `button = control` lines under a section per layer.

```ini
[play]          ; nothing held
R1 = PRESETS+
[function]      ; L2 held
Y = FX
[knobs]         ; R2 held
stick-l-v = KNOB1+
[keys]          ; L2 and R2 held
[navigate]      ; the slider down (or Mode: NAVIGATE)
A = SEL
[labels]        ; shown beside a control's name: "KNOB1 = Cutoff"
KNOB1 = Cutoff
[settings]
presets_repeat_ms = 200   ; 40..1000
root = A3                 ; F3..G5
shape = MINOR             ; MAJOR, MINOR, FIFTHS, ROW
latch = off               ; R2 does not latch
stick_deadzone = 30       ; percent
```

Buttons: `up down left right A B X Y L1 R1 start select L3 R3 F1 F2`, and the stick axes
`stick-l-v stick-l-h stick-r-v stick-r-h`.

Controls:

- `none`;
- the 14 buttons `OCT- OCT+ FX SEL ENV LFO EDIT GLO HOME SAVE ARP SEQ PLAY REC` (down while the
  Brick button is held; `SCL`, this port's name for SEL before, still reads as SEL);
- `note1` … `note4`, and `key C4` for a fixed key from F3 to G5;
- the encoders `SELECT+ SELECT- PRESETS+ PRESETS- ALGORITHM+ ALGORITHM- KNOB1+` … `KNOB4-` and
  the pot `MASTER+ MASTER-` (they repeat while held);
- `focus KNOB1` … `focus KNOB4`, `focus ALGORITHM`, `focus MASTER` (what `knob-up` and
  `knob-down` turn), and `knob-prev knob-next`;
- `root-down root-up root-octave-down root-octave-up shape-prev shape-next`;
- `menu`, `firmwares` (back to the picker), `latch-held`, `unlatch-all`, `play-navigate`.

`[panel]` is read as `[function]`, for older files. Older cursor lines (`cursor-up`,
`press-cursor`, …) are left out, each with a line in `fm1.log`. The editor rewrites the file and
keeps no comments.

## F1, F2, the slider and the LEDs

The port reads F1 (key code 59, the left button under the screen), F2 (60, the right one) and the
slider (switch code 1: 0 with the slider up, PLAY; 1 down, NAVIGATE) from the Brick's input
devices. If your Brick's codes differ, set them in `fm1/input.conf`
([configuration.md](configuration.md#inputconf)).

### LEDs (Brick Pro)

| `sunxi_led` | Where | Shows while a firmware runs |
|---|---|---|
| 9 | under F1 | blinks red while REC is on |
| 8 | under F2 | amber while a function button is latched |
| 10–13 | the ring round the left stick | lights when KNOB1 or KNOB2 turns, fades over about 1 s; faintly in KNOBS while KNOB1/2 is chosen |
| 14–17 | the ring round the right stick | the same for KNOB3/KNOB4 |
| 0–7 | the back, along the top | the layer held, dimmed: FUNCTION amber, KNOBS cyan, KEYS pink; nothing in PLAY or NAVIGATE; blinks red with REC |
| 18–22 | the rear shoulder buttons | as the back |

The colours are mixed for the LEDs (RGB 255/110/0, 0/150/255, 255/15/50), not copied from the
screen: the LEDs' green is much brighter than their red and blue. A thread of its own writes them,
at most 30 times a second and only what changed.

KNULLI's RGB service (`knulli-rgb`) redraws every LED about 30 times a second. With `leds = on`
(the default) the port pauses the service only while it shows something on an LED, and lets it go
on as soon as all are dark, when you leave the firmware, and on every exit, a crash included.
`FM-1.sh` continues the service again after the port in every case. `leds = auto` uses the LEDs
only while the service is not running. `leds = off` never touches them.

## The firmware picker

### LOCAL

One card per firmware family: a firmware and its other versions (the same hub id, or the same
name once version words like `v1.92`, `new` or `beta` are left out). A card has a square picture,
the name and version, the maker and licence, tags and two lines about it. The picture is the
firmware's own screen as you last left it here, else the hub's picture of it ([hub.md](hub.md)),
else art made from the name. Chips on the picture: the kind (or LOCAL), READY or BOOTING (the
firmwares boot behind the picker), UPDATE when the hub has a newer version, or WITHDRAWN. Tags:
the save's date, the last speed here ("1.00x", amber under 0.95x, "does not run", "not tried"),
"+N versions".

| Button | Does |
| --- | --- |
| left / right | previous / next family |
| up / down | version (shown as pills under the card) |
| A or START | play. A firmware still booting starts the moment it is ready (B cancels) |
| Y | everything about it |
| X | delete: asks first, then asks about its save (Y deletes it, B keeps it) |
| L1 / R1 | LOCAL / HUB |
| B | exit |

**A new version keeps your presets.** When you play a firmware that has no save yet and another
version of it has one, a sheet asks whether to take presets from that version. A copies that save
and its button layout, B starts empty, up/down chooses the source. The other save is only read.
You are asked once per firmware. Saves of deleted packages count too. Whether old presets work in
a new version is up to the firmware.

The first start shows a short hint about L2, R2, MENU and F1 once.

### HUB

The FM-1 firmwares on [The Firmware Hub](https://thefirmwarehub.com), as a grid of smaller cards:
the maker's picture where the hub's list names one, the kind, and INSTALLED, UPDATE, BETA or NEW.
Needs Wi-Fi.

| Button | Does |
| --- | --- |
| D-pad | move |
| A | download into LOCAL (a bar on the card; B cancels) |
| Y | maker, licence, description, source |
| X | sort: most installed, newest, by name |
| START | read the hub's list again (at most once a day) |
| L1 / B | back to LOCAL |

"not here" means no open licence or no release to download from. "maker's site" means the maker
gives it out on their own page only. Everything from the hub is untested here until you have run
it. How the client behaves: [hub.md](hub.md).

## On a computer

When the port runs on a Mac ([building.md](building.md#the-port-on-the-mac)), the keyboard stands
in for the Brick:

| Key | Brick button |
| --- | --- |
| arrows | D-pad |
| Return | A |
| Backspace | B |
| Z | X |
| X | Y |
| Q / W | L1 / R1 |
| 1 / 2 | L2 / R2 |
| Space | START |
| Esc | SELECT |
| Tab | MENU |
| A / S | L3 / R3 |
| F1 / F2 | F1 / F2 |
