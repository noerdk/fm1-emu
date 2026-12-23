use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering},
        mpsc, Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use fm1_soc::{
    machine::{Machine, Options},
    stock_from_package, Action, Board, Stock, FLASH_SIZE,
};
use gfx::Surf;
use sdl2::{
    controller::{Axis, Button, GameController},
    event::Event,
    keyboard::Keycode,
    pixels::{Color, PixelFormatEnum},
    rect::Rect,
    render::{Texture, WindowCanvas},
};
use sha2::{Digest, Sha256};

const LCD: u32 = 240;
/// The screen in logical pixels (the Brick's own 1024x768): while a firmware runs, the LCD at 3.2x
/// on the left (as before, when the logical size was 320x240) and a column for the controls right
/// of it; the picker uses all of it.
const SCREEN_W: u32 = 1024;
const SCREEN_H: u32 = 768;
const LCD_PX: u32 = 768;
const SIDE_W: u32 = SCREEN_W - LCD_PX;

fn main() -> Result<(), String> {
    let dir = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| ".".into());
    // The cores' inexact speed-ups this port runs with, unless the environment says otherwise:
    // the high-level peripheral models (fm1-soc's hle.rs) and the JIT's limit checked at loop
    // edges (fm1-core). Both are off by default in the cores, which keep the exact model.
    for name in ["FM1_HLE", "FM1_LOOP_BUDGET"] {
        if std::env::var_os(name).is_none() {
            std::env::set_var(name, "1");
        }
    }
    let saves = dir.join("saves");
    fs::create_dir_all(&saves).map_err(|error| error.to_string())?;
    // (deep8) before SDL starts its threads: they inherit this thread's CPUs
    keep_off_emulator_cpus();
    let sdl = sdl2::init()?;
    let video = sdl.video()?;
    let audio = sdl.audio()?;
    let controllers = sdl.game_controller()?;
    let mut pads: Vec<GameController> = (0..controllers.num_joysticks()?)
        .filter_map(|index| controllers.open(index).ok())
        .collect();
    for pad in &pads {
        // (which physical button SDL calls what: KNULLI hands ports its own mapping)
        eprintln!("Controller: {} mapping {}", pad.name(), pad.mapping());
        PRO.fetch_or(pad.name().contains("Pro"), Ordering::Relaxed);
    }
    // (u1) F1, F2 and the slider from evdev; the LEDs under F1 and F2
    evin::start(&dir);
    leds::init();

    let mut window = video.window("FM-1", 1024, 768);
    if std::env::var_os("FM1_WINDOWED").is_none() {
        window.fullscreen_desktop();
    }
    let mut canvas = window
        .build()
        .map_err(|error| error.to_string())?
        .into_canvas()
        .build()
        .map_err(|error| error.to_string())?;
    canvas
        .set_logical_size(SCREEN_W, SCREEN_H)
        .map_err(|error| error.to_string())?;
    eprintln!("Picker ready. Renderer: {}", canvas.info().name);
    let creator = canvas.texture_creator();
    // (u2) the picker's cards, header and panels: textures drawn once, moved by copies
    let mut gallery = Gallery::new(&creator);
    let mut events = sdl.event_pump()?;
    test_pad(&sdl)?;
    test_script(&sdl)?;
    midi::start();
    usbaudio::start();
    // (the core 1 worker, if a machine starts one, finds its machine's slot and pins itself as its
    // first act)
    let _ = fm1_soc::par::WORKER_START.set(worker_start);
    park::install();
    let mut picker = Picker::new(&dir, &saves, &audio)?;
    // (testing: FM1_AUTOSTART=<index> plays that package (by name order) and quits after it;
    // FM1_AUTOSTART_DELAY_MS waits that long in the picker first (default 0: at once, before the
    // picker is drawn). FM1_AUTOSTART=<index>,<index>,... plays them in turn, with the wait before
    // each; a run but the last has to end by itself: FM1_TEST_BACK_SECS=<n> leaves a firmware
    // after n seconds as SELECT does)
    let mut autostart: std::collections::VecDeque<usize> =
        std::env::var("FM1_AUTOSTART").unwrap_or_default().split(',').filter_map(|v| v.parse::<usize>().ok()).filter(|&index| index < picker.packages.len()).collect();
    let autostarted = !autostart.is_empty();
    let mut menu = Menu::new(&dir, autostarted);
    let auto_delay = Duration::from_millis(std::env::var("FM1_AUTOSTART_DELAY_MS").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0));
    picker.start_preboots();
    let mut picker_start = Instant::now();
    let mut loop_start = picker_start;

    loop {
        if autostarted && picker_start.elapsed() >= auto_delay {
            let Some(index) = autostart.pop_front() else { return Ok(()) };
            if picker.play(index, &mut canvas, &mut events)? || autostart.is_empty() {
                return Ok(());
            }
            picker.start_preboots();
            picker_start = Instant::now();
            loop_start = picker_start;
            menu.dirty = true;
        }
        let pending: Vec<_> = events.poll_iter().collect();
        let mut act = Act::None;
        for event in pending {
            if let Event::ControllerDeviceAdded { which, .. } = event {
                if let Ok(pad) = controllers.open(which) {
                    eprintln!("Controller: {} mapping {}", pad.name(), pad.mapping());
                    PRO.fetch_or(pad.name().contains("Pro"), Ordering::Relaxed);
                    pads.push(pad);
                }
            }
            if let Event::ControllerDeviceRemoved { which, .. } = event {
                pads.retain(|pad| pad.instance_id() != which);
            }
            if let Event::Quit { .. } = event {
                eprintln!("Picker received SDL quit");
                act = Act::Quit;
                break;
            }
            let Some((pad, true)) = picker.padin.read(&event) else { continue };
            act = menu.input(pad, &mut picker);
            if !matches!(act, Act::None) {
                eprintln!("Picker input: {event:?}");
                break;
            }
        }
        // (u1) F1, F2 and the slider mean nothing in the picker
        let _ = evin::drain();
        picker.poll();
        menu.poll(&mut picker);
        if matches!(act, Act::None) {
            act = menu.tick(&picker, Instant::now());
        }
        match act {
            Act::None => {}
            Act::Quit => {
                gallery.log();
                picker.pre.log_passes();
                return Ok(());
            }
            Act::Play(index) => {
                gallery.log();
                let name = picker.locals[index].name.clone();
                menu.notice = match picker.play(index, &mut canvas, &mut events) {
                    Ok(true) => return Ok(()),
                    Ok(false) => picker.left_note(index),
                    Err(error) => {
                        eprintln!("{error}");
                        format!("{name} does not run: {error}")
                    }
                };
                // back in the picker: boot the firmwares again behind it (the one just
                // left from the save `play` wrote)
                picker.start_preboots();
                menu.after_play(&picker, index);
                loop_start = Instant::now();
            }
        }
        let shots: Vec<String> = test_requests().into_iter().filter_map(|r| r.strip_prefix("shot=").map(str::to_string)).collect();
        gallery.frame(&mut canvas, &menu, &mut picker, shots.first().map(String::as_str))?;
        thread::sleep(Duration::from_millis(if menu.moving(Instant::now()) { 8 } else { 16 }));
        // (how long a pass of this loop takes while firmwares boot behind it, for the log)
        let now = Instant::now();
        picker.pre.pass(now - loop_start);
        loop_start = now;
    }
}

/// A firmware package in the local folder, as the picker lists it.
struct Local {
    /// the file's name, and that without its extension
    file: String,
    name: String,
    size: u64,
    /// of the package (hex): its save's name, its run record's key, what the hub's list is matched by
    sha: String,
    /// its save's time (seconds since 1970), if it has one
    save: Option<u64>,
    /// the hub's entry with this package's sha256
    hub: Option<Arc<hub::Entry>>,
    /// the hub lists a newer version of the firmware this file is a package of
    update: Option<String>,
    /// downloaded here from the hub, and the hub no longer lists the firmware
    withdrawn: bool,
    /// (u3) its screen as last left (`saves/<sha>.screen`): the file's time
    screen: Option<u64>,
}

/// (p5) A save that a firmware without one could start from.
#[derive(Clone)]
struct Carry {
    sha: String,
    /// its firmware's name (the file's, without .fwsc)
    name: String,
    /// the save's time
    when: u64,
    /// its firmware is in the local folder (else it was deleted, and the save kept)
    here: bool,
}

/// (p5) A firmware's name without its version: lower case, the words split at anything but
/// letters and digits, and version words left out (`1`, `92`, `v1`, `v102b`, `rc2`, `new`,
/// `beta`, ...). `SHRUB v1.92` and `shrub-new` both give `shrub`. None if under two letters are left.
fn name_stem(name: &str) -> Option<String> {
    const WORDS: [&str; 15] = ["new", "newest", "latest", "old", "beta", "alpha", "final", "update", "fix", "test", "release", "version", "ver", "firmware", "fw"];
    let lower = name.to_lowercase();
    let mut out = String::new();
    for tok in lower.split(|c: char| !c.is_alphanumeric()).filter(|t| !t.is_empty()) {
        let bare = tok.strip_prefix('v').or_else(|| tok.strip_prefix("rc")).unwrap_or(tok);
        let version = bare.starts_with(|c: char| c.is_ascii_digit()) && bare.chars().filter(|c| c.is_alphabetic()).count() <= 2;
        if !version && !WORDS.contains(&tok) {
            out += tok;
        }
    }
    (out.chars().count() >= 2).then_some(out)
}

/// What the picker needs to list and start firmwares.
struct Picker<'a> {
    fw_dir: PathBuf,
    /// the local packages, sorted by name (`packages`), and what the list shows of each
    packages: Vec<PathBuf>,
    locals: Vec<Local>,
    /// the order they are listed in: the one used last first, then by when each last ran
    order: Vec<usize>,
    saves: &'a Path,
    /// the file that remembers the last firmware chosen (its file name), next to the log
    last: PathBuf,
    /// how each firmware ran on this device (`fm1.runs`, next to `fm1.last`)
    runs: Runs,
    hub: hub::Hub,
    /// the hub's list as `locals` were last matched against it
    hub_seen: u64,
    audio: &'a sdl2::AudioSubsystem,
    pre: Preboots,
    padin: PadIn,
}

impl<'a> Picker<'a> {
    fn new(dir: &Path, saves: &'a Path, audio: &'a sdl2::AudioSubsystem) -> Result<Picker<'a>, String> {
        let fw_dir = dir.join("firmware");
        let packages = packages(&fw_dir)?;
        let mut picker = Picker {
            fw_dir,
            pre: Preboots::new(packages.len()),
            packages,
            locals: Vec::new(),
            order: Vec::new(),
            saves,
            last: dir.join("fm1.last"),
            runs: Runs::load(dir.join("fm1.runs")),
            hub: hub::Hub::new(dir.join("hub")),
            hub_seen: 0,
            audio,
            padin: PadIn::default(),
        };
        picker.describe();
        Ok(picker)
    }

    /// Read what the list shows of each package: size, sha256, save.
    fn describe(&mut self) {
        self.locals = self
            .packages
            .iter()
            .map(|path| {
                let bytes = fs::read(path).unwrap_or_default();
                let sha = format!("{:x}", Sha256::digest(&bytes));
                Local {
                    file: path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
                    name: path.file_stem().unwrap_or_default().to_string_lossy().into_owned(),
                    size: bytes.len() as u64,
                    sha,
                    save: None,
                    hub: None,
                    update: None,
                    withdrawn: false,
                    screen: None,
                }
            })
            .collect();
        self.refresh();
    }

    /// The parts of the list that change while the picker is shown: saves, the order, the hub's
    /// entries.
    fn refresh(&mut self) {
        let last = fs::read_to_string(&self.last).unwrap_or_default();
        for local in &mut self.locals {
            let save = self.saves.join(format!("{}.flash", local.sha));
            local.save = fs::metadata(save).ok().map(|m| m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs()));
            let screen = self.saves.join(format!("{}.screen", local.sha));
            local.screen = fs::metadata(screen).ok().map(|m| m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs()));
        }
        let mut order: Vec<usize> = (0..self.locals.len()).collect();
        order.sort_by_key(|&i| {
            let l = &self.locals[i];
            (l.file != last.trim(), std::cmp::Reverse(self.runs.get(&l.sha).map_or(0, |r| r.when)), i)
        });
        self.order = order;
        let (catalog, gen) = self.hub.catalog();
        self.hub_seen = gen;
        let installed = self.hub.installed();
        // (p5) beside every save, the name of its firmware (and the hub's id of it): a save whose
        // firmware is deleted can still be offered to a later version of it
        for local in self.locals.iter().filter(|l| l.save.is_some()) {
            let id = catalog.as_ref().and_then(|c| c.entries.iter().find(|e| e.sha256 == local.sha)).map(|e| e.id.clone()).or_else(|| installed.iter().find(|i| i.sha == local.sha).map(|i| i.id.clone()));
            let text = format!("{}\t{}\n", local.file, id.unwrap_or_default());
            let path = self.saves.join(format!("{}.name", local.sha));
            if fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
                let _ = fs::write(&path, text);
            }
        }
        for local in &mut self.locals {
            (local.hub, local.update, local.withdrawn) = (None, None, false);
            let Some(catalog) = &catalog else { continue };
            local.hub = catalog.entries.iter().find(|e| e.sha256 == local.sha).cloned();
            match (&local.hub, installed.iter().find(|i| i.sha == local.sha)) {
                // (remembered, so that a newer version on the hub can be told later)
                (Some(e), None) => self.hub.remember(&local.sha, &e.id, &e.version, &local.file, false),
                (None, Some(was)) => match catalog.entries.iter().find(|e| e.id == was.id) {
                    Some(newer) => {
                        local.update = Some(newer.version.clone());
                        local.hub = Some(Arc::new(hub::Entry { version: was.version.clone(), ..(**newer).clone() }));
                    }
                    None => local.withdrawn = was.downloaded,
                },
                _ => {}
            }
        }
    }

    /// The local folder changed (a download, a delete): list it again. A machine booted behind
    /// the picker stays with its package; one whose package is gone is dropped.
    fn rescan(&mut self) {
        let Ok(new) = packages(&self.fw_dir) else { return };
        self.pre.relist(&self.packages, &new);
        self.packages = new;
        self.describe();
    }

    fn start_preboots(&mut self) {
        self.refresh();
        // (p5) not a firmware that will ask about taking another version's save when chosen: it
        // would boot with an empty flash, and be dropped if the save is taken
        let rank: Vec<usize> = self.order.iter().copied().filter(|&i| self.carry_candidates(i).is_empty()).collect();
        self.pre.start(&self.packages, self.saves, &rank);
    }

    /// (p5) The keys that say "the same firmware" for carrying a save over: the hub's id of it
    /// (its entry, or the record of a download), and its name with version words left out (file
    /// name and the hub's name). No firmware is named here.
    fn family(&self, index: usize, installed: &[hub::Installed]) -> Vec<String> {
        let l = &self.locals[index];
        let mut keys = Vec::new();
        if let Some(e) = &l.hub {
            keys.push(format!("hub:{}", e.id));
            keys.extend(name_stem(&e.name).map(|n| format!("name:{n}")));
        }
        if let Some(i) = installed.iter().find(|i| i.sha == l.sha) {
            keys.push(format!("hub:{}", i.id));
        }
        keys.extend(name_stem(&l.name).map(|n| format!("name:{n}")));
        keys
    }

    /// (p5) For a firmware with no save that was never asked about it: the saves of what looks
    /// like another version of it (`family`), newest save first. From the local list, and from
    /// saves whose firmware was deleted (their `<sha>.name`, written beside every save).
    fn carry_candidates(&self, index: usize) -> Vec<Carry> {
        let Some(l) = self.locals.get(index) else { return Vec::new() };
        if l.save.is_some() || self.saves.join(format!("{}.carry", l.sha)).exists() {
            return Vec::new();
        }
        let installed = self.hub.installed();
        let mine = self.family(index, &installed);
        if mine.is_empty() {
            return Vec::new();
        }
        let mut out: Vec<Carry> = Vec::new();
        for (i, other) in self.locals.iter().enumerate() {
            let Some(when) = other.save else { continue };
            if other.sha == l.sha || out.iter().any(|c| c.sha == other.sha) {
                continue;
            }
            if self.family(i, &installed).iter().any(|k| mine.contains(k)) {
                out.push(Carry { sha: other.sha.clone(), name: other.name.clone(), when, here: true });
            }
        }
        // saves of firmwares no longer in the folder
        for entry in fs::read_dir(self.saves).into_iter().flatten().flatten() {
            let path = entry.path();
            let Some(sha) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".name")) else { continue };
            if sha.len() != 64 || self.locals.iter().any(|o| o.sha == sha) || out.iter().any(|c| c.sha == sha) {
                continue;
            }
            let save = self.saves.join(format!("{sha}.flash"));
            let Some(when) = fs::metadata(&save).ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()) else { continue };
            let text = fs::read_to_string(&path).unwrap_or_default();
            let mut f = text.trim_end().split('\t');
            let file = f.next().unwrap_or("").to_string();
            let id = f.next().unwrap_or("");
            let name = file.strip_suffix(".fwsc").unwrap_or(&file).to_string();
            let mut keys: Vec<String> = name_stem(&name).map(|n| format!("name:{n}")).into_iter().collect();
            if !id.is_empty() {
                keys.push(format!("hub:{id}"));
            }
            if keys.iter().any(|k| mine.contains(k)) {
                out.push(Carry { sha: sha.to_string(), name, when, here: false });
            }
        }
        out.sort_by_key(|c| std::cmp::Reverse(c.when));
        out
    }

    /// (p5) Take `from`'s save (and its button layout) for the firmware `index`: copied, the
    /// source is only read. The choice is remembered in `<sha>.carry`, so it is asked once.
    fn carry_over(&mut self, index: usize, from: &Carry) -> Result<(), String> {
        let sha = self.locals[index].sha.clone();
        let (src, dst) = (self.saves.join(format!("{}.flash", from.sha)), self.saves.join(format!("{sha}.flash")));
        if dst.exists() {
            return Err("it has a save already".into());
        }
        let len = fs::metadata(&src).map_err(|e| format!("{}: {e}", src.display()))?.len();
        if len != FLASH_SIZE as u64 {
            return Err(format!("{} is not a flash save ({len} bytes)", src.display()));
        }
        let temp = dst.with_extension("tmp");
        fs::copy(&src, &temp).and_then(|_| fs::rename(&temp, &dst)).map_err(|e| {
            let _ = fs::remove_file(&temp);
            format!("{}: {e}", dst.display())
        })?;
        let (csrc, cdst) = (self.saves.join(format!("{}.controls", from.sha)), self.saves.join(format!("{sha}.controls")));
        let controls = csrc.is_file() && !cdst.exists() && fs::copy(&csrc, &cdst).is_ok();
        let _ = fs::write(self.saves.join(format!("{sha}.carry")), format!("from\t{}\t{}\t{}\n", from.sha, from.name, from.when));
        eprintln!("Carry-over: {} takes the save of {} ({}, {}){}", self.locals[index].name, from.name, &from.sha[..12], ymd(from.when), if controls { " and its button layout" } else { "" });
        // (a machine booted behind the picker for it has the empty flash: not used)
        self.pre.discard(index);
        self.refresh();
        Ok(())
    }

    /// (p5) "Start empty": remembered, not asked again.
    fn carry_decline(&mut self, index: usize) {
        let sha = &self.locals[index].sha;
        let _ = fs::write(self.saves.join(format!("{sha}.carry")), "none\n");
        eprintln!("Carry-over: {} starts with an empty save", self.locals[index].name);
    }

    /// Once a pass of the picker's loop.
    fn poll(&mut self) {
        for (index, error) in self.pre.poll(&self.packages, self.saves) {
            // (a firmware that does not boot behind the picker: said in its row)
            let sha = self.locals[index].sha.clone();
            self.runs.set(Run { sha, when: now_unix(), ok: false, speed: 0, note: error });
        }
        if self.hub.catalog().1 != self.hub_seen {
            self.refresh();
        }
    }

    /// What the picker says after a firmware was left.
    fn left_note(&self, index: usize) -> String {
        match self.runs.get(&self.locals[index].sha) {
            Some(run) if !run.ok => format!("{} does not run: {}", self.locals[index].name, run.note),
            _ => String::new(),
        }
    }

    /// Run the chosen firmware until the user leaves it. True: quit.
    fn play(&mut self, index: usize, canvas: &mut WindowCanvas, events: &mut sdl2::EventPump) -> Result<bool, String> {
        let sha = self.locals[index].sha.clone();
        let result = self.play_inner(index, canvas, events);
        if let Err(error) = &result {
            self.runs.set(Run { sha, when: now_unix(), ok: false, speed: 0, note: error.clone() });
        }
        result
    }

    fn play_inner(&mut self, index: usize, canvas: &mut WindowCanvas, events: &mut sdl2::EventPump) -> Result<bool, String> {
        let path = self.packages[index].clone();
        let path = &path;
        if let Some(name) = path.file_name() {
            let _ = fs::write(&self.last, name.to_string_lossy().as_bytes());
        }
        self.pre.log_passes();
        // the chosen firmware's machine if it was booted behind the picker; every other one is
        // told to stop (and is joined once this run has ended, or by then)
        let session = match self.pre.take(index) {
            Some(session) => {
                session.shared.go.store(true, Ordering::SeqCst);
                session.shared.wake();
                session
            }
            None => {
                // as before preboot: decode here, then the emulator thread
                let loaded = load(path, self.saves)?;
                Session::spawn(path, self.saves, Start::Direct(Box::new(loaded)))?
            }
        };
        // (p5) this firmware's button layout: fm1/saves/<sha>.controls
        let profile = ProfileFile { path: Some(self.saves.join(format!("{}.controls", self.locals[index].sha))), firmware: self.locals[index].name.clone() };
        let result = run_live(&session.shared, &session.cmd_tx, self.audio, canvas, events, &mut self.padin, profile);
        // (u3) the screen as the user left it: the picture on this firmware's card
        if let Ok(lcd) = session.shared.lcd.lock() {
            let fb = &lcd.1;
            let n = LCD as usize;
            if fb.len() == n * n && fb.iter().any(|&p| p != fb[0]) {
                let sha = &self.locals[index].sha;
                let path = self.saves.join(format!("{sha}.screen"));
                let temp = path.with_extension("screen-tmp");
                if fs::write(&temp, pics::screen_file(n, n, fb)).and_then(|_| fs::rename(&temp, &path)).is_ok() {
                    pics::forget(&format!("S{sha}"));
                    eprintln!("Screen kept for the picker: {}", path.display());
                }
            }
        }
        session.shared.stop.store(true, Ordering::Relaxed);
        let _ = session.cmd_tx.send(Cmd::Stop);
        session.shared.wake();
        let joined = session.worker.join();
        // (the emulator thread was the device's only writer: close it once that thread is gone)
        let dev = session.shared.audio_dev.load(Ordering::Relaxed);
        if dev != 0 && dev != u32::MAX {
            // SAFETY: a device this run opened; nothing uses it any more
            unsafe { sdl2::sys::SDL_CloseAudioDevice(dev) };
        }
        self.pre.reap();
        if let Some(mb) = peak_rss_mb() {
            eprintln!("Memory: peak RSS {mb} MB");
        }
        let flash = joined.map_err(|_| "Emulator thread panicked".to_string())??;
        if let Some((save, flash)) = flash {
            let temp = save.with_extension("tmp");
            fs::write(&temp, &flash)
                .and_then(|_| fs::rename(&temp, &save))
                .map_err(|error| format!("{}: {error}", save.display()))?;
        }
        // how it ran here, for the list: the mean speed of its 5 s windows (the first left out
        // if there were more: it has the start in it)
        let sha = self.locals[index].sha.clone();
        let s = &session.shared;
        let (windows, sum, first) = (s.windows.load(Ordering::Relaxed), s.speed_sum.load(Ordering::Relaxed), s.speed_first.load(Ordering::Relaxed));
        if s.dead.load(Ordering::Relaxed) {
            self.runs.set(Run { sha, when: now_unix(), ok: false, speed: 0, note: "no LCD activity and no audio".into() });
        } else if windows > 0 {
            let speed = if windows > 1 { (sum - first as u64) / (windows as u64 - 1) } else { sum } as u32;
            self.runs.set(Run { sha, when: now_unix(), ok: true, speed, note: String::new() });
        } else if let Some(run) = self.runs.get(&sha).cloned() {
            self.runs.set(Run { when: now_unix(), ..run });
        }
        result
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// A day as YYYY-MM-DD (UTC) from seconds since 1970.
fn ymd(unix: u64) -> String {
    // (days to a civil date: Howard Hinnant's algorithm)
    let z = (unix / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    format!("{:04}-{m:02}-{d:02}", yoe + era * 400 + (m <= 2) as i64)
}

/// How a firmware ran on this device the last time.
#[derive(Clone)]
struct Run {
    sha: String,
    when: u64,
    /// it reached a steady state (a 5 s report window); else `note` says why not
    ok: bool,
    /// its speed, in hundredths of real time
    speed: u32,
    note: String,
}

/// `fm1.runs`: a line per firmware, tab-separated: sha256, time, ok|fail, speed x100, note.
struct Runs {
    path: PathBuf,
    list: Vec<Run>,
}

impl Runs {
    fn load(path: PathBuf) -> Runs {
        let list = fs::read_to_string(&path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let mut f = line.split('\t');
                Some(Run { sha: f.next()?.into(), when: f.next()?.parse().ok()?, ok: f.next()? == "ok", speed: f.next()?.parse().ok()?, note: f.next().unwrap_or("").into() })
            })
            .collect();
        Runs { path, list }
    }

    fn get(&self, sha: &str) -> Option<&Run> {
        self.list.iter().find(|r| r.sha == sha)
    }

    fn set(&mut self, mut run: Run) {
        run.note = run.note.replace(['\t', '\n'], " ");
        eprintln!("Run record: {} {} {:.2}x {}", &run.sha[..run.sha.len().min(12)], if run.ok { "ok" } else { "fail" }, run.speed as f64 / 100.0, run.note);
        self.list.retain(|r| r.sha != run.sha);
        self.list.push(run);
        let text: String = self.list.iter().map(|r| format!("{}\t{}\t{}\t{}\t{}\n", r.sha, r.when, if r.ok { "ok" } else { "fail" }, r.speed, r.note)).collect();
        let temp = self.path.with_extension("tmp");
        let _ = fs::write(&temp, text).and_then(|_| fs::rename(&temp, &self.path));
    }

    /// For a list row: "ran 0.98x", "does not run", "not tried".
    fn word(&self, sha: &str) -> String {
        match self.get(sha) {
            Some(run) if run.ok => format!("ran {:.2}x", run.speed as f64 / 100.0),
            Some(_) => "does not run".into(),
            None => "not tried".into(),
        }
    }
}

/// A firmware package read and decoded, with its save.
struct Loaded {
    stock: Stock,
    /// the flash save, if there is one
    image: Option<Vec<u8>>,
    save: PathBuf,
    jit: bool,
    mhz: u64,
    /// (deep12) the firmware's warm list
    warm: warm::Warm,
    /// (M1) the package's sha256
    sha: String,
    /// (M2) the new engine runs it (`eng::choose`)
    engine: bool,
}

fn load(path: &Path, saves: &Path) -> Result<Loaded, String> {
    eprintln!("Loading {}", path.display());
    let package = fs::read(path).map_err(|error| error.to_string())?;
    let sha = format!("{:x}", Sha256::digest(&package));
    let save = saves.join(format!("{sha}.flash"));
    let warm = warm::Warm::open(saves, &sha);
    let stock = stock_from_package(&package, None).map_err(|error| error.to_string())?;
    let jit = std::env::var_os("FM1_NO_JIT").is_none();
    // (M2) every firmware runs at the same clock (FM1_MHZ, else 240)
    let engine = eng::choose(&sha);
    let mhz = guest_mhz();
    let image = match fs::read(&save) {
        Ok(image) if image.len() == FLASH_SIZE => Some(image),
        Ok(_) => return Err(format!("Invalid flash save: {}", save.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.to_string()),
    };
    eprintln!("Firmware decoded. Initializing emulator (JIT: {jit}, guest clock {mhz} MHz, engine: {})", if engine { "new" } else { "upstream" });
    Ok(Loaded { stock, image, save, jit, mhz, warm, sha, engine })
}

/// How a machine's threads start.
enum Start {
    /// chosen in the picker and not booted behind it: as before preboot
    Direct(Box<Loaded>),
    /// booted behind the picker: muted, no LCD, no input, unpaced, parked once ready. `second`:
    /// on the CPUs the picker's threads use, at a lower priority, until chosen.
    Preboot { second: bool },
}

/// A machine with its emulator thread (and core 1 worker, if the machine starts one).
struct Session {
    name: String,
    shared: Arc<Shared>,
    cmd_tx: mpsc::Sender<Cmd>,
    /// the save's path and the flash to write there, if the machine was played and changed it
    worker: thread::JoinHandle<Result<Option<(PathBuf, Vec<u8>)>, String>>,
    /// its `park::Slot`'s number
    slot: usize,
}

impl Session {
    fn spawn(path: &Path, saves: &Path, start: Start) -> Result<Session, String> {
        let name = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        let slot = park::Slot::take().ok_or("No free machine slot")?;
        let index = slot.0;
        let shared = Arc::new(Shared::default());
        let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>();
        let worker = {
            let (shared, name, path, saves) = (shared.clone(), name.clone(), path.to_path_buf(), saves.to_path_buf());
            // The emulator runs on a thread of its own (it builds the machine there: its compiled
            // code stays with the thread that made it); the SDL thread keeps input and drawing.
            thread::Builder::new()
                .name("fm1-emu".into())
                .spawn(move || {
                    let result = machine_thread(&shared, &cmd_rx, &name, &path, &saves, start, &slot);
                    shared.stop.store(true, Ordering::Relaxed);
                    // (`slot` goes last: the machine and its worker thread are gone by now)
                    result
                })
                .map_err(|error| error.to_string())?
        };
        Ok(Session { name, shared, cmd_tx, worker, slot: index })
    }
}

/// The emulator thread, from the package to the end of the run.
fn machine_thread(
    shared: &Shared,
    cmd_rx: &mpsc::Receiver<Cmd>,
    name: &str,
    path: &Path,
    saves: &Path,
    start: Start,
    slot: &park::Slot,
) -> Result<Option<(PathBuf, Vec<u8>)>, String> {
    // (the worker this thread's machine starts inherits the mark, and so knows its slot)
    slot.mark_thread();
    shared.emu_tid.store(os_tid(), Ordering::Relaxed);
    let (loaded, preboot) = match start {
        Start::Direct(loaded) => {
            slot.set_tune(tune_for("FM1_CORE1_CPU"));
            tune_thread("fm1-emu", "FM1_EMU_CPU");
            (*loaded, None)
        }
        Start::Preboot { second } => {
            let (emu, core1) = if second { (tune_second(0), tune_second(1)) } else { (tune_for("FM1_EMU_CPU"), tune_for("FM1_CORE1_CPU")) };
            slot.set_tune(core1);
            apply_tune("fm1-emu", 0, emu, false);
            (load(path, saves)?, Some(second))
        }
    };
    let Loaded { stock, image, save, jit, mhz, mut warm, sha, engine } = loaded;
    let mut machine = Machine::from_stock(stock, &Options { jit, sfc: true, mhz, ..Options::default() });
    // (M1) the new engine for a firmware that passed on it (core 0 on it from here on); the guard,
    // dropped before the machine, gives the machine back to upstream's code
    let _ = &sha;
    let _eng = engine.then(|| eng::attach(&mut machine, name));
    if eng::active() {
        // (its warm list is upstream's JIT's: neither recorded nor written by an engine session)
        warm.not_applied(name, "the new engine");
    } else {
        // (deep12) record what this session builds and compiles, for the warm list
        warm.record(&mut machine);
    }
    if machine.soc.board != Board::Fm1 {
        return Err("Choose a firmware package for the FM-1.".into());
    }
    if let Some(image) = &image {
        machine.soc.restore_flash(image);
    }
    drop(image);
    let initial_flash = machine.soc.flash.mem.clone();
    let mut how = "not prebooted".to_string();
    let mut watch = None;
    if let Some(second) = preboot {
        eprintln!("Emulator initialized ({name})");
        let mut w = BootWatch::preboot(&machine);
        let ready = match preboot_run(&mut machine, shared, name, &mut w, slot, &mut warm)? {
            // dropped: never played, so nothing of it is saved
            None => return Ok(None),
            Some(ready) => ready,
        };
        // chosen: to the CPUs and the priority of a firmware that runs, the worker too
        if second {
            apply_tune("fm1-emu", 0, tune_for("FM1_EMU_CPU"), true);
            slot.set_tune(tune_for("FM1_CORE1_CPU"));
            slot.retune_worker();
        }
        slot.unpark_worker();
        let now_ms = machine.soc.periph.ms();
        if ready {
            how = format!("resumed at guest {now_ms} ms");
        } else {
            // not ready yet: the boot goes on unpaced with its audio muted, now with the LCD
            // shown and input taken, until the firmware's least boot time (or the next whole
            // guest second if that is past). Not until it is ready: with notes played at once
            // the emulator never gets ahead of real time (Baud Girl), and the two steady seconds
            // do not come; muted to a later cap it stayed silent for 11 s (section 13).
            w.cap_ms = w.cap_ms.min(w.min_ms.max(now_ms));
            how = format!("chosen before ready at guest {now_ms} ms");
            watch = Some(w);
        }
        test_keys(&mut machine, now_ms);
    } else {
        test_keys(&mut machine, 0);
        eprintln!("Emulator initialized");
        warm.not_applied(name, "not prebooted");
    }
    warm.at_choice(&machine);
    emulate(&mut machine, shared, cmd_rx, watch, &how)?;
    // (deep12) a clean end (back to the picker, or quit): the warm list merged and written
    if !eng::active() {
        warm.finish(&mut machine, name);
    }
    Ok((machine.soc.flash.mem != initial_flash).then(|| (save, machine.soc.flash.mem.clone())))
}

/// (testing) FM1_TEST_KEYS: scripted input, from `base_ms` of guest time on (the moment a
/// prebooted firmware is chosen; 0 for one that boots in view).
fn test_keys(machine: &mut Machine, base_ms: u64) {
    // (M1, testing: `<mode>+<key id>`: the mode, and that key tapped for 100 ms at 0.5 s first;
    // Hortator's pads sound only after its key 12)
    let v = std::env::var("FM1_TEST_KEYS").ok();
    let (mode, tap) = match v.as_deref().and_then(|v| v.split_once('+')) {
        Some((m, id)) => (Some(m.to_string()), id.parse::<u8>().ok()),
        None => (v.clone(), None),
    };
    if let Some(id) = tap {
        for (ms, down) in [(500, true), (600, false)] {
            let at = machine.soc.periph.cycle_of_ms(base_ms + ms);
            machine.soc.periph.script.push_back((at, Action::Key { id, down }));
        }
    }
    match mode.as_deref() {
        None => {}
        // (testing: played single notes, as a player does: from 1 s, a note every 250 ms
        // held 120 ms, stepping through 12 keys, for 10 minutes)
        Some("play") => {
            for i in 0..2400u64 {
                let id = 21 + ((i * 5) % 12) as u8;
                let (on, off) = (machine.soc.periph.cycle_of_ms(base_ms + 1000 + i * 250), machine.soc.periph.cycle_of_ms(base_ms + 1000 + i * 250 + 120));
                machine.soc.periph.script.push_back((on, Action::Key { id, down: true }));
                machine.soc.periph.script.push_back((off, Action::Key { id, down: false }));
            }
        }
        // (testing: a lighter hand: from 1 s, a note every 500 ms held 200 ms)
        Some("slow") => {
            for i in 0..1200u64 {
                let id = 21 + ((i * 5) % 12) as u8;
                let (on, off) = (machine.soc.periph.cycle_of_ms(base_ms + 1000 + i * 500), machine.soc.periph.cycle_of_ms(base_ms + 1000 + i * 500 + 200));
                machine.soc.periph.script.push_back((on, Action::Key { id, down: true }));
                machine.soc.periph.script.push_back((off, Action::Key { id, down: false }));
            }
        }
        // (testing: as `play`, and the panel used: an encoder turned every 700 ms, EDIT
        // and HOME pressed in turn every 3 s)
        Some("use") => {
            let mut push = |ms: u64, a: Action| {
                let at = machine.soc.periph.cycle_of_ms(base_ms + ms);
                machine.soc.periph.script.push_back((at, a));
            };
            for i in 0..2400u64 {
                let id = 21 + ((i * 5) % 12) as u8;
                push(1000 + i * 250, Action::Key { id, down: true });
                push(1000 + i * 250 + 120, Action::Key { id, down: false });
            }
            for i in 0..850u64 {
                push(1350 + i * 700, Action::Enc { enc: (i % 4) as u8, clicks: if i % 2 == 0 { 2 } else { -2 } });
            }
            for i in 0..200u64 {
                let id = if i % 2 == 0 { 6 } else { 8 };
                push(2100 + i * 3000, Action::Key { id, down: true });
                push(2100 + i * 3000 + 100, Action::Key { id, down: false });
            }
            let s = &mut machine.soc.periph.script;
            s.make_contiguous().sort_by_key(|e| e.0);
        }
        // (testing: `seq:<key id>@<ms>,...`: each key pressed for 100 ms at that time)
        Some(list) if list.starts_with("seq:") => {
            for (id, ms) in list[4..].split(',').filter_map(|x| x.split_once('@')).filter_map(|(id, ms)| Some((id.parse::<u8>().ok()?, ms.parse::<u64>().ok()?))) {
                for (ms, down) in [(ms, true), (ms + 100, false)] {
                    let at = machine.soc.periph.cycle_of_ms(base_ms + ms);
                    machine.soc.periph.script.push_back((at, Action::Key { id, down }));
                }
            }
        }
        // (testing: no scripted input, whatever the launcher set)
        Some("none") => {}
        // (testing: hold three notes from 0.8 s on, as the benchmarks do)
        Some(_) => {
            for (ms, id) in [(800, 21), (900, 25), (1000, 28)] {
                let at = machine.soc.periph.cycle_of_ms(base_ms + ms);
                machine.soc.periph.script.push_back((at, Action::Key { id, down: true }));
            }
        }
    }
}

/// Is a boot over? Counted in guest seconds: ready once two in a row each took at most 0.95 s of
/// the emulator thread (it keeps ahead of real time with room) at or after `min_ms` of guest time,
/// or at `cap_ms` whatever the speed. With `steady`, a guest second counts only if core 0 also ran
/// within 10% of the instructions of the second before it: the firmware has settled.
struct BootWatch {
    mark_ms: u64,
    mark_time: Duration,
    time: Duration,
    good: u32,
    min_ms: u64,
    cap_ms: u64,
    steady: bool,
    /// core 0's instruction count at the mark, and what the guest second before it ran
    mark_insns: u64,
    before: u64,
    /// the last whole guest second: its length in guest ms and the thread's time for it
    last: (u64, Duration),
}

impl BootWatch {
    fn new(machine: &Machine, min_ms: u64, cap_ms: u64, steady: bool) -> BootWatch {
        BootWatch {
            mark_ms: machine.soc.periph.ms(),
            mark_time: Duration::ZERO,
            time: Duration::ZERO,
            good: 0,
            min_ms,
            cap_ms,
            steady,
            mark_insns: machine.cpu.insn_count,
            before: 0,
            last: (0, Duration::ZERO),
        }
    }

    /// For a boot behind the picker: two steady guest seconds ahead of real time, and no earlier
    /// than guest 7 s (FM1_PREBOOT_MIN_MS): the firmwares measured had drawn their boot and
    /// settled by then, and a long load can pass through two steady seconds on the way (one did
    /// at 2-3 s and 4-5 s). FM1_PREBOOT_CAP_MS (default 40000) is the latest.
    fn preboot(machine: &Machine) -> BootWatch {
        let get = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u64>().ok());
        let min = get("FM1_PREBOOT_MIN_MS").unwrap_or(7_000);
        BootWatch::new(machine, min, get("FM1_PREBOOT_CAP_MS").unwrap_or(40_000).max(min), true)
    }

    /// After a run of the machine that took `took`: is the boot over?
    fn step(&mut self, took: Duration, machine: &Machine) -> bool {
        let now_ms = machine.soc.periph.ms();
        self.time += took;
        if now_ms < self.mark_ms + 1000 {
            return false;
        }
        // one guest second: kept ahead of real time with room?
        let t = self.time - self.mark_time;
        let ran = machine.cpu.insn_count - self.mark_insns;
        let ahead = t.as_secs_f64() <= 0.95 * (now_ms - self.mark_ms) as f64 / 1000.0;
        let steady = !self.steady || ran.abs_diff(self.before) * 10 <= self.before;
        self.good = if ahead && steady { self.good + 1 } else { 0 };
        self.last = (now_ms - self.mark_ms, t);
        (self.mark_ms, self.mark_time, self.mark_insns, self.before) = (now_ms, self.time, machine.cpu.insn_count, ran);
        (self.good >= 2 && now_ms >= self.min_ms) || now_ms >= self.cap_ms
    }
}

/// One step of the machine: 100,000 instructions of core 0. The one place `Machine::run` is called
/// from, and never inlined: with a single caller the whole of the emulator is compiled into this
/// function, laid out by its profile, as it was into `emulate` while that was the only caller
/// (portd8). With the preboot's calls beside it SHRUB ran 2% slower (section 13).
#[inline(never)]
fn run_step(machine: &mut Machine) -> Result<(), String> {
    if eng::active() {
        return eng::run(machine, 100_000);
    }
    machine.run(100_000)
}

/// (M1) The new engine (build/eng1: core 0 translated, upstream's Soc and core 1 machinery) for
/// the firmwares that passed on it, upstream's `Machine::run` for every other. FM1_ENGINE=upstream
/// (or 0) never uses it, FM1_ENGINE=eng (or 1) uses it for every firmware (testing). The engine
/// lives in a thread-local of the machine's thread; `Guard` (dropped before the machine) detaches
/// it. FM1_ENG_PROF=1: sample where the emulator thread is (translated code or not), reported per
/// window with the engine's counters.
mod eng {
    use fm1_soc::machine::Machine;
    use std::cell::RefCell;


    thread_local! {
        static AT: RefCell<Option<fm1_eng::run::Attached>> = const { RefCell::new(None) };
        static LAST: RefCell<(fm1_eng::engine::Stats, u64, u64, u64)> = RefCell::new(Default::default());
    }

    /// (M2) The new engine for every firmware (docs/engine.md: all 11 of the corpus passed on
    /// it), unless FM1_ENGINE=upstream (or 0).
    pub fn choose(_sha: &str) -> bool {
        default_on()
    }

    pub fn default_on() -> bool {
        !matches!(std::env::var("FM1_ENGINE").ok().as_deref(), Some("upstream") | Some("0"))
    }

    pub struct Guard(*mut Machine);

    impl Drop for Guard {
        fn drop(&mut self) {
            if let Some(at) = AT.with(|a| a.borrow_mut().take()) {
                // SAFETY: the guard is a local declared after the machine in the same function, so
                // it is dropped first, while the machine is alive and not borrowed
                at.detach(unsafe { &mut *self.0 });
            }
        }
    }

    pub fn attach(m: &mut Machine, name: &str) -> Guard {
        let at = fm1_eng::run::Attached::new(m, false);
        eprintln!("Engine: the new engine (M2b, perf mode, core 1 on the engine unless FM1_ENG_CORE1=0, core 1 lag {} cycles) for {name}; FM1_ENGINE=upstream turns it off", fm1_eng::run::CORE1_LAG);
        if std::env::var_os("FM1_ENG_PROF").is_some() {
            let ok = fm1_eng::prof::start_thread(1000, at.eng.code_range());
            eprintln!("Engine: sampling the emulator thread every 1 ms of its CPU time: {}", if ok { "on" } else { "refused" });
        }
        AT.with(|a| *a.borrow_mut() = Some(at));
        Guard(m as *mut Machine)
    }

    pub fn active() -> bool {
        AT.with(|a| a.borrow().is_some())
    }

    pub fn run(m: &mut Machine, n: u32) -> Result<(), String> {
        AT.with(|a| a.borrow_mut().as_mut().expect("engine attached").run(m, n))
    }

    /// One line per report window: what the engine did in it (and where the thread was).
    pub fn report(guest_s: f64) {
        AT.with(|a| {
            let a = a.borrow();
            let Some(at) = a.as_ref() else { return };
            let s = at.eng.stats.clone();
            fm1_eng::prof::set_range(at.eng.code_range());
            let (pin, pout) = (fm1_eng::prof::IN.load(std::sync::atomic::Ordering::Relaxed), fm1_eng::prof::OUT.load(std::sync::atomic::Ordering::Relaxed));
            LAST.with(|l| {
                let mut l = l.borrow_mut();
                let (o, i0, o0) = (&l.0, l.1, l.2);
                let per = |a: u64, b: u64| (a - b) as f64 / guest_s;
                let (di, dout) = (pin - i0, pout - o0);
                eprintln!(
                    "Engine: per guest s {:.0} k entries, {:.0} k I/O, {:.0} k escapes, {:.0} k interpreted, {} translated, {} faults; translated {:.2}% of core 0's insns{}",
                    per(s.entries, o.entries) / 1e3,
                    per(s.io_calls, o.io_calls) / 1e3,
                    per(s.esc_calls, o.esc_calls) / 1e3,
                    per(s.interp_insns, o.interp_insns) / 1e3,
                    s.translated - o.translated,
                    s.faults - o.faults,
                    100.0 * (s.trans_insns - o.trans_insns) as f64 / ((s.trans_insns - o.trans_insns) + (s.interp_insns - o.interp_insns)).max(1) as f64,
                    if di + dout > 0 { format!("; samples outside translated code {:.0}% ({} of {})", 100.0 * dout as f64 / (di + dout) as f64, dout, di + dout) } else { String::new() },
                );
                *l = (s, pin, pout, 0);
            });
        });
    }
}

/// A firmware booting behind the picker: the machine runs as fast as it goes, its samples thrown
/// away, no LCD frame taken, no input given (the picker sends none, and scripted test input
/// starts at the choice), until `watch` calls it ready. Then the thread parks: it waits on a
/// condition variable and its core 1 worker is stopped (`park`), so neither uses a CPU. Parking is
/// between two `Machine::run` calls, where the worker has no run in hand, and guest time is the
/// machine's own count of cycles, so for the guest nothing happened in between.
/// Some(ready): chosen (while parked, or before the boot was ready); None: dropped.
fn preboot_run(machine: &mut Machine, shared: &Shared, name: &str, watch: &mut BootWatch, slot: &park::Slot, wl: &mut warm::Warm) -> Result<Option<bool>, String> {
    let start = Instant::now();
    let trace = std::env::var_os("FM1_PREBOOT_TRACE").is_some_and(|v| v != "0");
    // (the loudest sample of the guest second before this one, and of this one so far)
    let mut peak = (0u16, 0u16);
    let loudest = |m: &Machine| m.soc.periph.audio.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
    let ready = loop {
        if shared.stop.load(Ordering::Relaxed) {
            eprintln!("Preboot drop: {name} while booting, at guest {} ms, {:.1} s after its start", machine.soc.periph.ms(), start.elapsed().as_secs_f64());
            return Ok(None);
        }
        if shared.go.load(Ordering::SeqCst) {
            break false;
        }
        let step = Instant::now();
        run_step(machine)?;
        peak.1 = peak.1.max(loudest(machine));
        machine.soc.periph.audio.clear();
        let mark = watch.mark_ms;
        let done = watch.step(step.elapsed(), machine);
        if watch.mark_ms != mark {
            peak = (peak.1, 0);
        }
        if trace && watch.mark_ms != mark {
            eprintln!(
                "Preboot trace: {name} guest {} ms: {} ms took {:.0} ms, core 0 {:.0} M insns, LCD revision {}, audio halves {}, good {}",
                watch.mark_ms, watch.last.0, watch.last.1.as_secs_f64() * 1000.0, watch.before as f64 / 1e6, machine.soc.lcd.revision, machine.soc.periph.audio_halves, watch.good,
            );
        }
        if done {
            break true;
        }
    };
    let now_ms = machine.soc.periph.ms();
    if !ready {
        wl.not_applied(name, "chosen before the boot was ready");
        eprintln!("Preboot resume: {name} chosen before ready, at guest {now_ms} ms, {:.1} s after its start; the boot goes on in view, unpaced and muted until guest {} ms", start.elapsed().as_secs_f64(), watch.min_ms.max(now_ms));
        return Ok(Some(false));
    }
    // (the watchdog of a boot behind the picker: a firmware that has drawn nothing and started
    // no audio by the time its boot counts as over does not run here)
    let silent = (machine.soc.lcd.revision == 0 && machine.soc.periph.audio_halves == 0) || std::env::var_os("FM1_TEST_DEAD").is_some();
    if silent && std::env::var("FM1_WATCHDOG_SECS").map_or(true, |v| v != "0") {
        return Err(format!("no LCD activity and no audio by guest {now_ms} ms"));
    }
    let why = if watch.good >= 2 { "two steady guest seconds ahead of real time" } else { "guest-time cap" };
    eprintln!("Preboot ready: {name} after {:.1} s, at guest {now_ms} ms ({why})", start.elapsed().as_secs_f64());
    // FM1_PREBOOT_WARM=<n> (default 0: off; inexact): once ready, n muted notes are played to the
    // machine (the test load's: one every 250 ms, held 120 ms), so that the code a played note
    // runs is compiled before the firmware is chosen. The machine then runs on until its output
    // has been as quiet as before the notes for half a guest second and its screen is as it was
    // or still (at most 10 s), so no tail is left to sound and no level meter left up. The firmware has still heard keys nobody pressed: whatever it remembers of a
    // note (a glide's last pitch, which voice is next) is that of the last warm-up note.
    let warm = std::env::var("FM1_PREBOOT_WARM").ok().and_then(|v| v.parse::<u64>().ok()).filter(|&n| (1..=64).contains(&n));
    if let Some(n) = warm {
        let picture = |m: &Machine| m.soc.lcd.fb.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &p| (h ^ p as u64).wrapping_mul(0x0100_0000_01b3));
        let (at, rev0, pic0) = (Instant::now(), machine.soc.lcd.revision, picture(machine));
        for i in 0..n {
            let id = 21 + ((i * 5) % 12) as u8;
            for (ms, down) in [(100 + i * 250, true), (100 + i * 250 + 120, false)] {
                let cycle = machine.soc.periph.cycle_of_ms(now_ms + ms);
                machine.soc.periph.script.push_back((cycle, Action::Key { id, down }));
            }
        }
        let (quiet, released) = (peak.0.max(peak.1).saturating_add(8), now_ms + 100 + n * 250);
        let mut quiet_since = released;
        let mut drawn = (machine.soc.lcd.revision, released);
        while !shared.stop.load(Ordering::Relaxed) && !shared.go.load(Ordering::SeqCst) {
            run_step(machine)?;
            let at_ms = machine.soc.periph.ms();
            if loudest(machine) > quiet {
                quiet_since = quiet_since.max(at_ms);
            }
            machine.soc.periph.audio.clear();
            if machine.soc.lcd.revision != drawn.0 {
                drawn = (machine.soc.lcd.revision, at_ms);
            }
            // (and the screen as it was, a level meter fallen back, or nothing drawn for a second)
            let settled = at_ms >= quiet_since + 500 && (at_ms >= drawn.1 + 1000 || picture(machine) == pic0);
            if at_ms >= released + 10_000 || settled {
                break;
            }
        }
        // (chosen or dropped on the way: no warm-up note is left to sound in view)
        if !machine.soc.periph.script.is_empty() {
            machine.soc.periph.script.clear();
            for id in 21..33 {
                machine.soc.periph.apply(&Action::Key { id, down: false });
            }
        }
        eprintln!(
            "Preboot warm: {name} played {n} muted notes, guest {now_ms} to {} ms in {:.1} s; LCD revision {rev0} to {}, picture {}",
            machine.soc.periph.ms(), at.elapsed().as_secs_f64(), machine.soc.lcd.revision, if picture(machine) == pic0 { "as before" } else { "changed" },
        );
    }
    // (deep12) the warm list built and compiled ahead, before the park (stops if chosen meanwhile)
    wl.apply(machine, name, &|| shared.go.load(Ordering::SeqCst) || shared.stop.load(Ordering::Relaxed));
    let now_ms = machine.soc.periph.ms();
    slot.park_worker();
    shared.phase.store(PHASE_PARKED, Ordering::SeqCst);
    let (worker_tid, worker_cpu) = (slot.worker_tid(), thread_cpu_ms(slot.worker_tid()));
    eprintln!("Preboot park: {name} (emulator thread waiting, core 1 worker {})", if slot.has_worker() { "stopped" } else { "not started" });
    let parked = Instant::now();
    {
        let mut guard = shared.park.0.lock().map_err(|_| "park lock")?;
        while !shared.go.load(Ordering::SeqCst) && !shared.stop.load(Ordering::Relaxed) {
            guard = shared.park.1.wait(guard).map_err(|_| "park lock")?;
        }
    }
    let used = match (worker_cpu, thread_cpu_ms(worker_tid)) {
        (Some(a), Some(b)) => format!(", its worker used {} ms of CPU meanwhile", b.saturating_sub(a)),
        _ => String::new(),
    };
    if shared.stop.load(Ordering::Relaxed) {
        slot.unpark_worker();
        eprintln!("Preboot drop: {name} parked at guest {now_ms} ms for {:.1} s{used}", parked.elapsed().as_secs_f64());
        return Ok(None);
    }
    eprintln!("Preboot resume: {name} at guest {now_ms} ms, parked for {:.1} s{used}", parked.elapsed().as_secs_f64());
    Ok(Some(true))
}

/// FM1_PREBOOT (default 1): boot the firmwares behind the picker. `1`: two at once, the last one
/// chosen on the emulator's CPUs and the other on the two CPUs left, at a lower priority; `seq`:
/// one after the other, the last one chosen first; `0`: none, a firmware boots when chosen.
#[derive(Clone, Copy, PartialEq)]
enum PrebootMode {
    Off,
    Both,
    Seq,
}

/// At most this many firmwares are booted behind the picker (a machine is ~110 MB of resident
/// memory on the Brick: 148 MB peak with one, 259 MB with two)
const PREBOOT_MOST: usize = 2;

/// The machines booting or parked behind the picker, by package.
struct Preboots {
    mode: PrebootMode,
    sessions: Vec<Option<Session>>,
    /// packages whose preboot failed: they are loaded when chosen, as before, and say why then
    failed: Vec<bool>,
    /// packages still to start, in order (`seq`)
    queue: Vec<usize>,
    /// dropped machines' threads on their way out
    reapers: Vec<thread::JoinHandle<()>>,
    started: Instant,
    all_ready: bool,
    /// the picker loop's passes while a firmware boots, and otherwise: count, total, longest
    passes: [(u32, Duration, Duration); 2],
}

impl Preboots {
    fn new(packages: usize) -> Preboots {
        let mode = match std::env::var("FM1_PREBOOT").as_deref() {
            Ok("0") => PrebootMode::Off,
            Ok("seq") => PrebootMode::Seq,
            _ => PrebootMode::Both,
        };
        Preboots {
            mode,
            sessions: (0..packages).map(|_| None).collect(),
            failed: vec![false; packages],
            queue: Vec::new(),
            reapers: Vec::new(),
            started: Instant::now(),
            all_ready: false,
            passes: Default::default(),
        }
    }

    /// Start booting behind the picker: the first firmwares of the picker's list (`rank`: the
    /// one chosen last first, then by when each last ran), as many as are not booted already.
    fn start(&mut self, packages: &[PathBuf], saves: &Path, rank: &[usize]) {
        if self.mode == PrebootMode::Off {
            return;
        }
        self.reap();
        let have = self.sessions.iter().flatten().count();
        let mut order: Vec<usize> = rank.iter().copied().filter(|&i| i < packages.len() && !self.failed[i] && self.sessions[i].is_none()).collect();
        order.truncate(PREBOOT_MOST.saturating_sub(have));
        if order.is_empty() {
            return;
        }
        self.queue = order;
        self.started = Instant::now();
        self.all_ready = false;
        self.passes = Default::default();
        while !self.queue.is_empty() {
            // (`both`: the second one shares CPUs with the picker)
            let second = self.sessions.iter().flatten().count() > 0;
            self.spawn_next(packages, saves, second);
            if self.mode == PrebootMode::Seq {
                break;
            }
        }
    }

    fn spawn_next(&mut self, packages: &[PathBuf], saves: &Path, second: bool) {
        let index = self.queue.remove(0);
        match Session::spawn(&packages[index], saves, Start::Preboot { second }) {
            Ok(session) => {
                eprintln!("Preboot start: {}{}", session.name, if second { " (on the picker's CPUs)" } else { "" });
                self.sessions[index] = Some(session);
            }
            Err(error) => {
                eprintln!("Preboot of {} not started: {error}", packages[index].display());
                self.failed[index] = true;
            }
        }
    }

    /// How many are still booting
    fn booting(&self) -> usize {
        self.sessions.iter().flatten().filter(|s| s.shared.phase.load(Ordering::Relaxed) == PHASE_BOOT && !s.worker.is_finished()).count()
    }

    /// Once a pass of the picker: a preboot that ended by itself failed (returned: the package
    /// and why, for the picker's record); `seq` starts the next one when nothing boots.
    fn poll(&mut self, packages: &[PathBuf], saves: &Path) -> Vec<(usize, String)> {
        let mut failures = Vec::new();
        if self.mode == PrebootMode::Off {
            return failures;
        }
        for index in 0..self.sessions.len() {
            if self.sessions[index].as_ref().is_some_and(|s| s.worker.is_finished()) {
                let session = self.sessions[index].take().expect("session");
                let why = match session.worker.join() {
                    Ok(Err(error)) => error,
                    Ok(Ok(_)) => "its boot ended by itself".into(),
                    Err(_) => "the emulator failed on it (panic)".into(),
                };
                eprintln!("Preboot of {} failed: {why}", session.name);
                failures.push((index, why));
                self.failed[index] = true;
            }
        }
        if self.booting() == 0 {
            if !self.queue.is_empty() {
                self.spawn_next(packages, saves, false);
            } else if !self.all_ready && self.sessions.iter().flatten().count() > 0 {
                self.all_ready = true;
                eprintln!(
                    "Preboot: all ready {:.1} s after the picker{}",
                    self.started.elapsed().as_secs_f64(),
                    peak_rss_mb().map_or(String::new(), |mb| format!("; peak RSS {mb} MB")),
                );
                self.log_passes();
            }
        }
        failures
    }

    /// The local folder was listed again (`old` to `new`): every machine stays with its package;
    /// one whose package is gone is dropped as `take` drops the ones not chosen.
    fn relist(&mut self, old: &[PathBuf], new: &[PathBuf]) {
        let mut sessions: Vec<Option<Session>> = (0..new.len()).map(|_| None).collect();
        let mut failed = vec![false; new.len()];
        for (index, path) in old.iter().enumerate() {
            let session = self.sessions.get_mut(index).and_then(|s| s.take());
            match new.iter().position(|p| p == path) {
                Some(at) => (sessions[at], failed[at]) = (session, self.failed.get(index).copied().unwrap_or(false)),
                None => {
                    if let Some(session) = session {
                        self.drop_session(session);
                    }
                }
            }
        }
        self.queue = self.queue.iter().filter_map(|&i| new.iter().position(|p| Some(p) == old.get(i))).collect();
        (self.sessions, self.failed) = (sessions, failed);
    }

    /// A machine not wanted any more: told to stop, moved off the emulator's CPUs, and joined on
    /// a thread of its own.
    fn drop_session(&mut self, session: Session) {
        session.shared.stop.store(true, Ordering::Relaxed);
        demote(session.shared.emu_tid.load(Ordering::Relaxed));
        demote(park::worker_tid(session.slot));
        session.shared.wake();
        let at = Instant::now();
        let reaper = thread::Builder::new().name("fm1-reap".into()).spawn(move || {
            let _ = session.worker.join();
            eprintln!("Preboot drop: {} threads joined after {:.0} ms", session.name, at.elapsed().as_secs_f64() * 1000.0);
        });
        if let Ok(reaper) = reaper {
            self.reapers.push(reaper);
        }
    }

    /// A pass of the picker's loop took this long (its 16 ms sleep included).
    fn pass(&mut self, took: Duration) {
        let p = &mut self.passes[(self.booting() == 0) as usize];
        *p = (p.0 + 1, p.1 + took, p.2.max(took));
    }

    fn log_passes(&mut self) {
        let f = |p: (u32, Duration, Duration)| format!("{} passes, mean {:.1} ms, longest {:.1} ms", p.0, p.1.as_secs_f64() * 1000.0 / p.0.max(1) as f64, p.2.as_secs_f64() * 1000.0);
        for (p, when) in self.passes.into_iter().zip(["while a firmware boots behind it", "with nothing booting"]) {
            if p.0 > 0 {
                eprintln!("Picker loop {when}: {}", f(p));
            }
        }
        self.passes = Default::default();
    }

    /// For the picker's list: what the firmware's machine is doing
    fn status(&self, index: usize) -> &'static str {
        match self.sessions.get(index).and_then(|s| s.as_ref()) {
            Some(s) if s.shared.phase.load(Ordering::Relaxed) == PHASE_PARKED => "ready",
            Some(_) => "booting",
            None => "",
        }
    }

    /// The chosen firmware's machine, if it was booted here and still runs; every other one is
    /// dropped: told to stop, moved off the emulator's CPUs, and joined on a thread of its own so
    /// that the chosen one does not wait for it.
    fn take(&mut self, index: usize) -> Option<Session> {
        self.queue.clear();
        let chosen = self.sessions[index].take().filter(|s| !s.worker.is_finished());
        let dropped: Vec<Session> = self.sessions.iter_mut().filter_map(|s| s.take()).collect();
        for session in dropped {
            self.drop_session(session);
        }
        chosen
    }

    /// (p5) The machine booted for this package, if any, is not wanted (its flash is not the one
    /// it will start from): dropped unsaved.
    fn discard(&mut self, index: usize) {
        self.queue.retain(|&i| i != index);
        if let Some(session) = self.sessions.get_mut(index).and_then(|s| s.take()) {
            eprintln!("Preboot drop: {} (its save changed)", session.name);
            self.drop_session(session);
        }
    }

    /// Wait for the dropped machines' threads.
    fn reap(&mut self) {
        for reaper in self.reapers.drain(..) {
            let _ = reaper.join();
        }
    }
}

impl Drop for Preboots {
    /// Leaving the picker: nothing booted behind it is saved.
    fn drop(&mut self) {
        for session in self.sessions.iter_mut().filter_map(|s| s.take()) {
            session.shared.stop.store(true, Ordering::Relaxed);
            session.shared.wake();
            let _ = session.worker.join();
        }
        self.reap();
    }
}


/// The firmware packages in the local folder, sorted by name. (The local source only: kept as
/// its own function, apart from whatever else the picker may list.)
fn packages(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).map_err(|error| format!("{}: {error}", dir.display()))? {
        let path = entry.map_err(|error| error.to_string())?.path();
        // (deep10) regular .fwsc files only, and none whose name starts with a dot: macOS leaves
        // a resource-fork file `._<name>.fwsc` beside each package it copies to a FAT card, and
        // the picker listed and prebooted those ("not an FM-1 update package")
        let hidden = path.file_name().is_none_or(|name| name.to_string_lossy().starts_with('.'));
        if !hidden
            && path.is_file()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("fwsc"))
        {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// The controller's buttons as the port names them: as printed on the Brick. (u1) L3 and R3 are
/// the Pro's stick clicks; F1 and F2 the two keys KNULLI's pad has beside the game buttons (they
/// come from evdev, `evin`, not from SDL's game controller).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Pad {
    Up,
    Down,
    Left,
    Right,
    A,
    B,
    X,
    Y,
    L1,
    R1,
    L2,
    R2,
    Start,
    Select,
    Menu,
    L3,
    R3,
    F1,
    F2,
}
const NPADS: usize = 19;

const PADS: [(&str, Pad); NPADS] = [
    ("up", Pad::Up),
    ("down", Pad::Down),
    ("left", Pad::Left),
    ("right", Pad::Right),
    ("A", Pad::A),
    ("B", Pad::B),
    ("X", Pad::X),
    ("Y", Pad::Y),
    ("L1", Pad::L1),
    ("R1", Pad::R1),
    ("L2", Pad::L2),
    ("R2", Pad::R2),
    ("start", Pad::Start),
    ("select", Pad::Select),
    ("menu", Pad::Menu),
    ("L3", Pad::L3),
    ("R3", Pad::R3),
    ("F1", Pad::F1),
    ("F2", Pad::F2),
];

/// (u1) The pad has sticks (a Brick Pro: its name says so, or a stick has moved).
static PRO: AtomicBool = AtomicBool::new(false);

/// SDL's events as presses and releases of `Pad` buttons. L2 and R2 are triggers to SDL (axes,
/// also where the pad has plain buttons there, as the Brick has): a press is the axis past half.
/// (u1) The sticks' positions are kept here (`axes`: left x, left y, right x, right y) and read by
/// the controls once a pass.
#[derive(Default)]
struct PadIn {
    triggers: [bool; 2],
    axes: [i16; 4],
}

impl PadIn {
    fn read(&mut self, event: &Event) -> Option<(Pad, bool)> {
        let of = |button: Button| {
            Some(match controller_button(button) {
                Button::DPadUp => Pad::Up,
                Button::DPadDown => Pad::Down,
                Button::DPadLeft => Pad::Left,
                Button::DPadRight => Pad::Right,
                Button::A => Pad::A,
                Button::B => Pad::B,
                Button::X => Pad::X,
                Button::Y => Pad::Y,
                Button::LeftShoulder => Pad::L1,
                Button::RightShoulder => Pad::R1,
                Button::Start => Pad::Start,
                Button::Back => Pad::Select,
                Button::Guide => Pad::Menu,
                Button::LeftStick => Pad::L3,
                Button::RightStick => Pad::R3,
                _ => return None,
            })
        };
        match *event {
            Event::ControllerButtonDown { button, .. } => Some((of(button)?, true)),
            Event::ControllerButtonUp { button, .. } => Some((of(button)?, false)),
            Event::ControllerAxisMotion { axis: axis @ (Axis::TriggerLeft | Axis::TriggerRight), value, .. } => {
                let (i, pad) = if axis == Axis::TriggerLeft { (0, Pad::L2) } else { (1, Pad::R2) };
                let down = value > 16_000;
                (std::mem::replace(&mut self.triggers[i], down) != down).then_some((pad, down))
            }
            Event::ControllerAxisMotion { axis, value, .. } => {
                let i = match axis {
                    Axis::LeftX => 0,
                    Axis::LeftY => 1,
                    Axis::RightX => 2,
                    _ => 3,
                };
                self.axes[i] = value;
                if value.unsigned_abs() > 12_000 && !PRO.swap(true, Ordering::Relaxed) {
                    eprintln!("Controls: a stick moved: the stick rows are shown");
                }
                None
            }
            // (u1) F1/F2 as SDL's raw joystick buttons, where evdev did not give them
            Event::JoyButtonDown { button_idx, .. } | Event::JoyButtonUp { button_idx, .. } if !evin::KEYS.load(Ordering::Relaxed) => {
                let conf = evin::conf();
                let pad = if button_idx == conf.sdl_f1 { Pad::F1 } else if button_idx == conf.sdl_f2 { Pad::F2 } else { return None };
                Some((pad, matches!(event, Event::JoyButtonDown { .. })))
            }
            Event::KeyDown { keycode: Some(key), repeat: false, .. } | Event::KeyUp { keycode: Some(key), .. } => {
                let pad = match key {
                    Keycode::Up => Pad::Up,
                    Keycode::Down => Pad::Down,
                    Keycode::Left => Pad::Left,
                    Keycode::Right => Pad::Right,
                    Keycode::Return => Pad::A,
                    Keycode::Backspace => Pad::B,
                    Keycode::Escape => Pad::Select,
                    Keycode::Space => Pad::Start,
                    Keycode::Z => Pad::X,
                    Keycode::X => Pad::Y,
                    Keycode::Q => Pad::L1,
                    Keycode::W => Pad::R1,
                    Keycode::Num1 => Pad::L2,
                    Keycode::Num2 => Pad::R2,
                    Keycode::Tab => Pad::Menu,
                    Keycode::A => Pad::L3,
                    Keycode::S => Pad::R3,
                    Keycode::F1 => Pad::F1,
                    Keycode::F2 => Pad::F2,
                    _ => return None,
                };
                Some((pad, matches!(event, Event::KeyDown { .. })))
            }
            _ => None,
        }
    }
}

fn controller_button(button: Button) -> Button {
    if std::env::var_os("FM1_KNULLI_LAYOUT").is_none() {
        return button;
    }
    // KNULLI maps the Brick's face buttons by position using SDL's Xbox labels (SDL's A is the
    // lower one, which the Brick prints B on): turned back to what is printed.
    match button {
        Button::A => Button::B,
        Button::B => Button::A,
        Button::X => Button::Y,
        Button::Y => Button::X,
        _ => button,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Local,
    Hub,
}

enum View {
    List,
    /// everything about the selected entry
    Info,
    /// "delete this firmware?"
    Delete,
    /// the firmware is deleted: "its save too?"
    DeleteSave { save: PathBuf, name: String },
    /// (p5) the chosen firmware has no save, and others that look like versions of it have:
    /// "take presets from ...?"
    Carry { index: usize, from: Vec<Carry>, sel: usize },
    /// (u2) the one-time hint about the controls (remembered in fm1/ui.ini)
    Coach,
    /// (u2) A on a firmware that still boots behind the picker: it starts once it is ready
    Waiting { index: usize, since: Instant },
}

/// What the picker's loop is to do after a button.
enum Act {
    None,
    Quit,
    /// the package with this index (in name order)
    Play(usize),
}

/// (u2) How long the picker's animations take.
const SLIDE: Duration = Duration::from_millis(180);
const FLIP: Duration = Duration::from_millis(220);
const ZOOM: Duration = Duration::from_millis(200);
const HUB_COLS: usize = 4;
const SORTS: [&str; 3] = ["Most installed", "Newest", "By name"];

fn ease(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t) * (1.0 - t) * (1.0 - t)
}

fn progress(since: Instant, took: Duration, now: Instant) -> f32 {
    (now.saturating_duration_since(since).as_secs_f32() / took.as_secs_f32()).min(1.0)
}

/// (u2) The firmware picker: LOCAL, one card per firmware family in a carousel (left/right),
/// its versions stacked behind it (up/down); HUB, The Firmware Hub's list as a grid of cards.
/// This is its state and what the buttons do; `Gallery` draws it.
struct Menu {
    tab: Tab,
    view: View,
    /// LOCAL: the families (`Picker::family`), each its packages last used first, and what the
    /// list was when they were made
    groups: Vec<Vec<usize>>,
    groups_sig: u64,
    /// the family shown and the version chosen in each (a place in its group)
    fam: usize,
    ver: Vec<usize>,
    /// HUB: the entry selected
    hsel: usize,
    notice: String,
    /// HUB: 0 most installed first, 1 newest first, 2 by name
    sort: u8,
    /// the hub's FM-1 entries in the chosen order, and the list they were made from
    rows: Vec<Arc<hub::Entry>>,
    rows_gen: u64,
    dirty: bool,
    /// animations: the carousel slides from `slide.0` (a family's place), a panel flips open,
    /// the card zooms into the screen before the firmware starts
    slide: (f32, Instant),
    flip: Instant,
    zoom: Option<(usize, Instant)>,
    /// fm1/ui.ini: the coach hint was shown
    ui_ini: PathBuf,
}

impl Menu {
    fn new(dir: &Path, autostarted: bool) -> Menu {
        let ui_ini = dir.join("ui.ini");
        let seen = fs::read_to_string(&ui_ini).unwrap_or_default().lines().any(|l| l.replace(' ', "") == "coach=seen");
        let long_ago = Instant::now() - Duration::from_secs(5);
        Menu {
            tab: Tab::Local,
            view: if seen || autostarted { View::List } else { View::Coach },
            groups: Vec::new(),
            groups_sig: u64::MAX,
            fam: 0,
            ver: Vec::new(),
            hsel: 0,
            notice: String::new(),
            sort: 0,
            rows: Vec::new(),
            rows_gen: u64::MAX,
            dirty: true,
            slide: (0.0, long_ago),
            flip: long_ago,
            zoom: None,
            ui_ini,
        }
    }

    /// The package chosen in LOCAL (an index in name order).
    fn chosen(&self) -> Option<usize> {
        let g = self.groups.get(self.fam)?;
        g.get(self.ver.get(self.fam).copied().unwrap_or(0).min(g.len() - 1)).copied()
    }

    /// The selected hub entry.
    fn hub_entry(&self) -> Option<&Arc<hub::Entry>> {
        self.rows.get(self.hsel)
    }

    /// Put the family of package `index`, and that version, in front.
    fn show(&mut self, index: usize) {
        for (g, members) in self.groups.iter().enumerate() {
            if let Some(v) = members.iter().position(|&i| i == index) {
                self.fam = g;
                self.ver[g] = v;
            }
        }
    }

    fn after_play(&mut self, picker: &Picker, index: usize) {
        self.regroup(picker, true);
        self.show(index);
        self.dirty = true;
    }

    /// The families, again when the list changed: grouped by `Picker::family` (a shared key),
    /// each family where its last used version is in the list (last used first).
    fn regroup(&mut self, picker: &Picker, force: bool) {
        let mut sig = picker.hub_seen.wrapping_mul(0x9e37_79b9);
        for &i in &picker.order {
            sig = sig.wrapping_mul(31).wrapping_add(i as u64 + 1);
        }
        for l in &picker.locals {
            sig = sig.wrapping_mul(31).wrapping_add(l.sha.len() as u64 + l.sha.as_bytes()[0] as u64);
        }
        if sig == self.groups_sig && !force {
            return;
        }
        let keep = self.chosen().and_then(|i| picker.locals.get(i)).map(|l| l.sha.clone());
        self.groups_sig = sig;
        let installed = picker.hub.installed();
        let keys: Vec<Vec<String>> = (0..picker.locals.len()).map(|i| picker.family(i, &installed)).collect();
        let mut groups: Vec<Vec<usize>> = Vec::new();
        for &i in &picker.order {
            match groups.iter_mut().find(|g| g.iter().any(|&j| keys[j].iter().any(|k| keys[i].contains(k)))) {
                Some(g) => g.push(i),
                None => groups.push(vec![i]),
            }
        }
        self.ver = vec![0; groups.len()];
        self.groups = groups;
        self.fam = self.fam.min(self.groups.len().saturating_sub(1));
        if let Some(at) = keep.and_then(|sha| picker.locals.iter().position(|l| l.sha == sha)) {
            self.show(at);
        }
        self.dirty = true;
    }

    /// Once a pass: the hub's list as it arrives, a download's end, the families.
    fn poll(&mut self, picker: &mut Picker) {
        let (catalog, gen) = picker.hub.catalog();
        if gen != self.rows_gen {
            self.rows_gen = gen;
            self.rows = catalog.map_or(Vec::new(), |c| c.entries.clone());
            self.sort_rows();
            self.dirty = true;
        }
        if let Some(done) = picker.hub.take_done() {
            match done {
                Ok(path) => {
                    picker.rescan();
                    self.regroup(picker, true);
                    if let Some(at) = picker.packages.iter().position(|p| *p == path) {
                        self.tab = Tab::Local;
                        self.show(at);
                    }
                    self.notice = format!("Installed {} (sha256 matches the hub's list). Untested here.", path.file_stem().unwrap_or_default().to_string_lossy());
                }
                Err(error) => self.notice = error,
            }
            self.dirty = true;
        }
        self.regroup(picker, false);
    }

    fn sort_rows(&mut self) {
        match self.sort {
            0 => self.rows.sort_by(|a, b| (b.installs, b.stars).cmp(&(a.installs, a.stars)).then(a.name.cmp(&b.name))),
            1 => self.rows.sort_by(|a, b| b.date.cmp(&a.date).then(a.name.cmp(&b.name))),
            _ => self.rows.sort_by_key(|e| e.name.to_lowercase()),
        }
    }

    /// Something moves on the screen now.
    fn moving(&self, now: Instant) -> bool {
        progress(self.slide.1, SLIDE, now) < 1.0 || progress(self.flip, FLIP, now) < 1.0 || self.zoom.is_some() || matches!(self.view, View::Waiting { .. })
    }

    /// The carousel's place now (a family's index, between two while it slides).
    fn place(&self, now: Instant) -> f32 {
        let (from, at) = self.slide;
        from + (self.fam as f32 - from) * ease(progress(at, SLIDE, now))
    }

    /// Once a pass: a firmware waited for has booted, a zoom has ended.
    fn tick(&mut self, picker: &Picker, now: Instant) -> Act {
        if let View::Waiting { index, since } = self.view {
            if picker.pre.status(index) != "booting" {
                eprintln!("Picker: {} booted after {} ms of waiting", picker.locals[index].name, since.elapsed().as_millis());
                self.view = View::List;
                self.zoom = Some((index, now));
                self.dirty = true;
            }
        }
        if let Some((index, at)) = self.zoom {
            if progress(at, ZOOM, now) >= 1.0 {
                self.zoom = None;
                self.dirty = true;
                return Act::Play(index);
            }
        }
        Act::None
    }

    fn open(&mut self, view: View) {
        self.view = view;
        self.flip = Instant::now();
    }

    fn input(&mut self, pad: Pad, picker: &mut Picker) -> Act {
        self.dirty = true;
        if self.zoom.is_some() {
            return Act::None;
        }
        if let View::Carry { index, ref from, sel } = self.view {
            match pad {
                Pad::Up => self.view = View::Carry { index, from: from.clone(), sel: sel.saturating_sub(1) },
                Pad::Down => self.view = View::Carry { index, from: from.clone(), sel: (sel + 1).min(from.len() - 1) },
                Pad::A => {
                    let chosen = from[sel].clone();
                    self.view = View::List;
                    match picker.carry_over(index, &chosen) {
                        Ok(()) => self.start(index, picker),
                        Err(error) => self.notice = format!("Could not take the save: {error}"),
                    }
                }
                Pad::B => {
                    self.view = View::List;
                    picker.carry_decline(index);
                    self.start(index, picker);
                }
                // (SELECT: back to the list, nothing decided)
                Pad::Select => self.view = View::List,
                _ => {}
            }
            return Act::None;
        }
        match self.view {
            View::List => return self.list_input(pad, picker),
            View::Coach => {
                let _ = fs::write(&self.ui_ini, "coach = seen\n");
                self.view = View::List;
            }
            View::Waiting { .. } => {
                if pad == Pad::B {
                    self.view = View::List;
                    self.notice.clear();
                }
            }
            View::Info => {
                if matches!(pad, Pad::B | Pad::Y | Pad::A) {
                    self.view = View::List;
                }
            }
            View::Delete => match pad {
                Pad::A => {
                    let Some(index) = self.chosen() else { return Act::None };
                    let (name, sha) = (picker.locals[index].name.clone(), picker.locals[index].sha.clone());
                    let path = picker.packages[index].clone();
                    self.view = View::List;
                    match fs::remove_file(&path) {
                        Ok(()) => {
                            eprintln!("Deleted {}", path.display());
                            picker.hub.forget(&sha);
                            picker.rescan();
                            self.regroup(picker, true);
                            self.notice = format!("Deleted {name}.");
                            // its save is kept unless asked for (and always if another copy of
                            // the same package is still here); its warm list (deep12: what its
                            // sessions compiled, no user data) goes with the firmware
                            let save = picker.saves.join(format!("{sha}.flash"));
                            if !picker.locals.iter().any(|l| l.sha == sha) {
                                for ext in ["warm", "warm-tmp", "carry", "screen"] {
                                    let warm = picker.saves.join(format!("{sha}.{ext}"));
                                    if fs::remove_file(&warm).is_ok() {
                                        eprintln!("Deleted warm list {}", warm.display());
                                    }
                                }
                                if save.is_file() {
                                    self.open(View::DeleteSave { save, name });
                                } else {
                                    // (p5) no save to keep it with: its button layout goes too
                                    let _ = fs::remove_file(picker.saves.join(format!("{sha}.controls")));
                                }
                            }
                        }
                        Err(error) => self.notice = format!("Could not delete {name}: {error}"),
                    }
                }
                Pad::B => self.view = View::List,
                _ => {}
            },
            View::DeleteSave { ref save, ref name } => match pad {
                Pad::Y => {
                    self.notice = match fs::remove_file(save) {
                        Ok(()) => {
                            eprintln!("Deleted save {}", save.display());
                            // (p5) and what goes with it: its button layout and its firmware's name
                            for ext in ["controls", "name"] {
                                let _ = fs::remove_file(save.with_extension(ext));
                            }
                            format!("Deleted {name} and its save.")
                        }
                        Err(error) => format!("Could not delete the save: {error}"),
                    };
                    self.view = View::List;
                }
                Pad::B => {
                    self.notice = format!("Deleted {name}. Its save is kept.");
                    self.view = View::List;
                }
                _ => {}
            },
            View::Carry { .. } => {}
        }
        Act::None
    }

    /// A firmware was chosen (and its save settled): zoom into it, or wait for its boot.
    fn start(&mut self, index: usize, picker: &Picker) {
        self.notice.clear();
        self.show(index);
        if picker.pre.status(index) == "booting" {
            self.view = View::Waiting { index, since: Instant::now() };
        } else {
            self.zoom = Some((index, Instant::now()));
        }
    }

    fn list_input(&mut self, pad: Pad, picker: &mut Picker) -> Act {
        match pad {
            Pad::L1 | Pad::R1 => {
                let to = if pad == Pad::R1 { Tab::Hub } else { Tab::Local };
                if to != self.tab {
                    self.tab = to;
                    self.notice.clear();
                    if to == Tab::Hub {
                        // (reads the hub's list if there is none here or it is over a day old)
                        picker.hub.open();
                    }
                }
                return Act::None;
            }
            _ => {}
        }
        if self.tab == Tab::Hub {
            return self.hub_input(pad, picker);
        }
        let now = Instant::now();
        match pad {
            Pad::Left | Pad::Right => {
                let to = if pad == Pad::Left { self.fam.saturating_sub(1) } else { (self.fam + 1).min(self.groups.len().saturating_sub(1)) };
                if to != self.fam {
                    self.slide = (self.place(now), now);
                    self.fam = to;
                }
            }
            Pad::Up | Pad::Down => {
                if let Some(g) = self.groups.get(self.fam) {
                    let v = &mut self.ver[self.fam];
                    *v = if pad == Pad::Up { v.saturating_sub(1) } else { (*v + 1).min(g.len() - 1) };
                }
            }
            Pad::B => return Act::Quit,
            Pad::A | Pad::Start => {
                if let Some(index) = self.chosen() {
                    if picker.locals[index].withdrawn {
                        self.notice = "The hub no longer lists this firmware: not loaded. X deletes it.".into();
                    } else {
                        // (p5) no save yet, and another version of it has one: ask first
                        let from = picker.carry_candidates(index);
                        if !from.is_empty() {
                            self.view = View::Carry { index, from, sel: 0 };
                            self.flip = now;
                            return Act::None;
                        }
                        self.start(index, picker);
                    }
                }
            }
            Pad::Y if self.chosen().is_some() => self.open(View::Info),
            Pad::X if self.chosen().is_some() => self.open(View::Delete),
            _ => {}
        }
        Act::None
    }

    fn hub_input(&mut self, pad: Pad, picker: &mut Picker) -> Act {
        let len = self.rows.len();
        match pad {
            Pad::Left => self.hsel = self.hsel.saturating_sub(1),
            Pad::Right => self.hsel = (self.hsel + 1).min(len.saturating_sub(1)),
            Pad::Up => self.hsel = self.hsel.saturating_sub(HUB_COLS),
            Pad::Down => self.hsel = (self.hsel + HUB_COLS).min(len.saturating_sub(1)),
            Pad::B => {
                if picker.hub.view().download.is_some() {
                    picker.hub.cancel();
                    self.notice = "Download cancelled.".into();
                } else {
                    self.tab = Tab::Local;
                    self.notice.clear();
                }
            }
            Pad::X => {
                self.sort = (self.sort + 1) % 3;
                self.sort_rows();
                self.hsel = 0;
            }
            Pad::Start => self.notice = picker.hub.refresh(),
            Pad::Y if self.hub_entry().is_some() => self.open(View::Info),
            Pad::A => {
                let Some(entry) = self.hub_entry().cloned() else { return Act::None };
                if let Some(at) = picker.locals.iter().position(|l| l.sha == entry.sha256) {
                    self.tab = Tab::Local;
                    self.show(at);
                    self.notice = format!("{} {} is here already.", entry.name, entry.version);
                } else if let Some(why) = entry.not_here() {
                    self.notice = format!("Not downloadable here ({why}). See {}", entry.site);
                } else {
                    match picker.hub.download(&entry, &picker.fw_dir) {
                        Ok(()) => self.notice = format!("Getting {} {}. B cancels.", entry.name, entry.version),
                        Err(error) => self.notice = error,
                    }
                }
            }
            _ => {}
        }
        Act::None
    }
}

/// (u2) What a card shows, made from a name only: a hue and an FM wave from its hash, and its
/// initials. No firmware's pictures.
struct Art {
    seed: u64,
    mono: String,
}

impl Art {
    fn of(key: &str, title: &str) -> Art {
        let mut seed: u64 = 0xcbf2_9ce4_8422_2325;
        for b in key.bytes() {
            seed = (seed ^ b as u64).wrapping_mul(0x100_0000_01b3);
        }
        // the initials: the title's first letter, and its second word's if that is short (FM-1
        // gives "F1"), version words left out
        let bare = split_version(title).0;
        let words: Vec<&str> = bare.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
        let mut mono: String = words.first().and_then(|w| w.chars().next()).map(|c| c.to_ascii_uppercase()).into_iter().collect();
        if let Some(w) = words.get(1).filter(|w| w.len() <= 2) {
            mono.extend(w.chars().next().map(|c| c.to_ascii_uppercase()));
        }
        if mono.is_empty() {
            mono = "?".into();
        }
        Art { seed, mono }
    }

    fn hue(&self) -> f32 {
        (self.seed % 360) as f32
    }

    /// Into the top `h` rows of `s`.
    fn draw(&self, s: &mut Surf, h: i32, mono: usize) {
        let w = s.w as i32;
        let hue = self.hue();
        let (top, bottom) = (gfx::hsv(hue, 0.55, 0.62), gfx::hsv(hue, 0.7, 0.24));
        for y in 0..h {
            s.rect(0, y, w, 1, gfx::mix(top, bottom, y as f32 / h as f32));
        }
        let bit = |n: u32, m: u64| (self.seed >> n) % m;
        // operators: rings
        for i in 0..4u32 {
            let r = (h as f32) * (0.22 + bit(8 + i * 5, 40) as f32 / 100.0);
            let cx = w as f32 * (0.15 + bit(12 + i * 7, 80) as f32 / 100.0);
            let cy = h as f32 * (0.2 + bit(16 + i * 3, 70) as f32 / 100.0);
            let c = gfx::hsv((hue + 40.0 + 70.0 * i as f32) % 360.0, 0.35, 1.0);
            s.aring(cx, cy, r, 2.0, c, 130, 0, h);
        }
        // the wave: a carrier modulated by a second sine (ratio and index from the hash)
        let ratio = 1.0 + bit(30, 4) as f32 * 0.5;
        let index = 0.6 + bit(34, 30) as f32 / 10.0;
        let cycles = 3.0 + bit(40, 6) as f32;
        let (mid, amp) = (h as f32 * 0.62, h as f32 * 0.16);
        let c = gfx::hsv((hue + 180.0) % 360.0, 0.4, 1.0);
        let at = |x: f32| {
            let p = x / w as f32 * std::f32::consts::TAU * cycles;
            mid - amp * (p + index * (p * ratio).sin()).sin()
        };
        // (a line through the points a pixel apart, as dots under a pixel apart along it)
        let mut prev = (0.0f32, at(0.0));
        for x in 1..=w {
            let next = (x as f32, at(x as f32));
            let len = ((next.0 - prev.0).powi(2) + (next.1 - prev.1).powi(2)).sqrt();
            let steps = (len / 0.8).ceil().max(1.0) as i32;
            for i in 0..steps {
                let f = i as f32 / steps as f32;
                s.dot(prev.0 + (next.0 - prev.0) * f, prev.1 + (next.1 - prev.1) * f, 1.4, c, 150);
            }
            prev = next;
        }
        // (u3: below the chips over the picture)
        s.txt(16, if mono == gfx::MONO { 36 } else { 30 }, mono, [246, 250, 248], &self.mono);
    }
}

/// (u2) A firmware's name split into a title and a version: version-like words at the end
/// (`v1.92`, `102`, `rc2`) are the version.
fn split_version(name: &str) -> (String, String) {
    let words: Vec<&str> = name.split_whitespace().collect();
    let mut cut = words.len();
    while cut > 1 {
        let w = words[cut - 1].trim_start_matches(['v', 'V']).trim_start_matches("rc");
        if w.starts_with(|c: char| c.is_ascii_digit()) {
            cut -= 1;
        } else {
            break;
        }
    }
    (words[..cut].join(" "), words[cut..].join(" "))
}

/// "13 Dec" from seconds since 1970.
fn day_month(unix: u64) -> String {
    let d = ymd(unix);
    let month = d.get(5..7).and_then(|m| m.parse::<usize>().ok()).unwrap_or(1);
    let day = d.get(8..10).and_then(|m| m.parse::<u32>().ok()).unwrap_or(1);
    format!("{day} {}", ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"][(month - 1).min(11)])
}

/// (u3) The picker's colours: The Firmware Hub's (its page's CSS variables), so the picker looks
/// like the hub it lists. The play screen keeps gfx's own.
mod hc {
    use super::gfx::Rgb;
    pub const BG: Rgb = [21, 18, 19];
    pub const PANEL: Rgb = [34, 30, 31];
    pub const PANEL2: Rgb = [46, 42, 43];
    pub const LINE: Rgb = [58, 52, 53];
    pub const FG: Rgb = [239, 232, 225];
    pub const TEXT: Rgb = [216, 208, 201];
    pub const DIM: Rgb = [163, 154, 148];
    pub const CYAN: Rgb = [66, 245, 245];
    pub const BLUE: Rgb = [175, 217, 244];
    pub const PINK: Rgb = [244, 192, 203];
    pub const BEIGE: Rgb = [230, 209, 185];
    pub const OK: Rgb = [95, 227, 161];
    pub const WARN: Rgb = [242, 196, 109];
    /// the hub's "beta" chip
    pub const ORANGE: Rgb = [240, 163, 90];
    pub const RED: Rgb = [240, 112, 104];
    /// the chips over a picture: the hub's rgba(14,12,13,.8), here solid
    pub const CHIP: Rgb = [14, 12, 13];
    /// an icon's unlit parts
    pub const OFF: Rgb = [92, 84, 85];
}

/// A tag: text on a rounded pill; where it ends.
fn pill(s: &mut Surf, x: i32, y: i32, size: usize, text: &str, bg: gfx::Rgb, fg: gfx::Rgb) -> i32 {
    let h = gfx::line_h(size) + 6;
    let w = gfx::tw(size, text) + 18;
    s.rrect(x, y, w, h, h / 2, bg, 255);
    s.txt(x + 9, y + 3, size, fg, text);
    x + w
}

/// (u3) A tag as the hub draws them: the colour's text on a faint wash of it; where it ends.
fn tag(s: &mut Surf, x: i32, y: i32, text: &str, c: gfx::Rgb) -> i32 {
    let h = gfx::line_h(gfx::S16) + 6;
    let w = gfx::tw(gfx::S16, text) + 18;
    s.rrect(x, y, w, h, h / 2, c, 40);
    s.txt(x + 9, y + 3, gfx::S16, c, text);
    x + w
}

/// (u3) A chip over a picture (the hub's: capitals on a dark plate); where it ends.
fn chip(s: &mut Surf, x: i32, y: i32, text: &str, c: gfx::Rgb) -> i32 {
    let text = text.to_uppercase();
    let w = gfx::tw(gfx::S16, &text) + 14;
    s.rrect(x, y, w, gfx::line_h(gfx::S16) + 4, 6, hc::CHIP, 215);
    s.txt(x + 7, y + 2, gfx::S16, c, &text);
    x + w
}

/// The four face buttons with one of them lit (0 X top, 1 A right, 2 B bottom, 3 Y left), or
/// the D-pad; where it ends.
fn icon(s: &mut Surf, x: i32, cy: i32, which: Option<usize>) -> i32 {
    let off = [(0, -9), (9, 0), (0, 9), (-9, 0)];
    match which {
        Some(lit) => {
            for (i, (dx, dy)) in off.into_iter().enumerate() {
                s.dot((x + 12 + dx) as f32, (cy + dy) as f32, 4.5, if i == lit { hc::FG } else { hc::OFF }, 255);
            }
        }
        None => {
            s.rrect(x + 4, cy - 4, 18, 8, 2, hc::FG, 255);
            s.rrect(x + 9, cy - 9, 8, 18, 2, hc::FG, 255);
        }
    }
    x + 30
}

/// A button's name in a small box (L1, R1, START); where it ends.
fn keycap(s: &mut Surf, x: i32, cy: i32, text: &str) -> i32 {
    let w = gfx::tw(gfx::S16, text) + 12;
    s.rrect(x, cy - 11, w, 22, 6, hc::LINE, 255);
    s.rrect(x + 1, cy - 10, w - 2, 20, 5, hc::PANEL2, 255);
    s.txt(x + 6, cy - 10, gfx::S16, hc::FG, text);
    x + w + 6
}

/// The footer's hints: each an icon (face button, D-pad or a key's name) and a word.
enum Hint {
    Face(usize),
    Pad,
    Key(&'static str),
}

fn hints(s: &mut Surf, y: i32, items: &[(Hint, &str)]) {
    s.rect(0, y, SCREEN_W as i32, SCREEN_H as i32 - y, hc::PANEL);
    s.rect(0, y, SCREEN_W as i32, 1, hc::LINE);
    let cy = y + 30;
    let mut x = 26;
    for (hint, word) in items {
        x = match hint {
            Hint::Face(i) => icon(s, x, cy, Some(*i)),
            Hint::Pad => icon(s, x, cy, None),
            Hint::Key(k) => keycap(s, x, cy, k),
        };
        x = s.txt(x + 4, cy - 13, gfx::S20, hc::FG, word) + 30;
    }
}

/// (u3) `pic` into `w` x `h` at (x, y) of `s`, the hub's way: whole (contained) and smoothed,
/// on a blurred and darkened cover of itself. Only where `s` is already drawn (its alpha: the
/// card's rounded corners stay round).
fn picture(s: &mut Surf, x: i32, y: i32, w: i32, h: i32, pic: &pics::Pic) {
    let (pw, ph) = (pic.w as f32, pic.h as f32);
    let at = |px: usize, py: usize| -> [f32; 4] {
        let p = &pic.px[(py * pic.w + px) * 4..][..4];
        [p[0] as f32, p[1] as f32, p[2] as f32, p[3] as f32]
    };
    // the blur: the picture as 8 x 8 means (alpha-weighted), spread bilinearly, at 45 %
    const G: usize = 8;
    let mut grid = [[0f32; 3]; G * G];
    for gy in 0..G {
        for gx in 0..G {
            let (x0, x1) = (gx * pic.w / G, ((gx + 1) * pic.w / G).max(gx * pic.w / G + 1).min(pic.w));
            let (y0, y1) = (gy * pic.h / G, ((gy + 1) * pic.h / G).max(gy * pic.h / G + 1).min(pic.h));
            let mut sum = [0f32; 4];
            for sy in (y0..y1).step_by(2) {
                for sx in (x0..x1).step_by(2) {
                    let p = at(sx, sy);
                    let a = p[3] / 255.0;
                    sum = [sum[0] + p[0] * a, sum[1] + p[1] * a, sum[2] + p[2] * a, sum[3] + a];
                }
            }
            let n = sum[3].max(1e-3);
            grid[gy * G + gx] = [sum[0] / n * 0.45, sum[1] / n * 0.45, sum[2] / n * 0.45];
        }
    }
    let lerp = |a: [f32; 3], b: [f32; 3], t: f32| [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t];
    // the picture's place: whole, centred
    let k = (w as f32 / pw).min(h as f32 / ph);
    let (dw, dh) = (pw * k, ph * k);
    let (ox, oy) = ((w as f32 - dw) / 2.0, (h as f32 - dh) / 2.0);
    for yy in 0..h {
        for xx in 0..w {
            let (sx, sy) = (x + xx, y + yy);
            if sx < 0 || sy < 0 || sx >= s.w as i32 || sy >= s.h as i32 {
                continue;
            }
            let i = (sy as usize * s.w + sx as usize) * 4;
            if s.px[i + 3] == 0 {
                continue;
            }
            let gx = (xx as f32 + 0.5) / w as f32 * G as f32 - 0.5;
            let gy = (yy as f32 + 0.5) / h as f32 * G as f32 - 0.5;
            let (gx0, gy0) = (gx.floor().clamp(0.0, (G - 1) as f32) as usize, gy.floor().clamp(0.0, (G - 1) as f32) as usize);
            let (gx1, gy1) = ((gx0 + 1).min(G - 1), (gy0 + 1).min(G - 1));
            let (tx, ty) = ((gx - gx0 as f32).clamp(0.0, 1.0), (gy - gy0 as f32).clamp(0.0, 1.0));
            let mut c = lerp(lerp(grid[gy0 * G + gx0], grid[gy0 * G + gx1], tx), lerp(grid[gy1 * G + gx0], grid[gy1 * G + gx1], tx), ty);
            // the picture over it
            let (u, v) = ((xx as f32 + 0.5 - ox) / k - 0.5, (yy as f32 + 0.5 - oy) / k - 0.5);
            if u > -1.0 && v > -1.0 && u < pw && v < ph {
                let (u0, v0) = (u.floor().max(0.0) as usize, v.floor().max(0.0) as usize);
                let (u1, v1) = ((u0 + 1).min(pic.w - 1), (v0 + 1).min(pic.h - 1));
                let (fu, fv) = ((u - u.floor()).clamp(0.0, 1.0), (v - v.floor()).clamp(0.0, 1.0));
                let (a, b, cc, d) = (at(u0.min(pic.w - 1), v0.min(pic.h - 1)), at(u1, v0.min(pic.h - 1)), at(u0.min(pic.w - 1), v1), at(u1, v1));
                let mut p = [0f32; 4];
                for ch in 0..4 {
                    p[ch] = (a[ch] * (1.0 - fu) + b[ch] * fu) * (1.0 - fv) + (cc[ch] * (1.0 - fu) + d[ch] * fu) * fv;
                }
                // (at the picture's own edge, a half pixel fades in)
                let edge = ((u + 1.0).min(pw - u) * k).clamp(0.0, 1.0) * ((v + 1.0).min(ph - v) * k).clamp(0.0, 1.0);
                let a = p[3] / 255.0 * edge;
                c = [c[0] + (p[0] - c[0]) * a, c[1] + (p[1] - c[1]) * a, c[2] + (p[2] - c[2]) * a];
            }
            s.px[i] = c[0] as u8;
            s.px[i + 1] = c[1] as u8;
            s.px[i + 2] = c[2] as u8;
        }
    }
}

/// (u3) The art (a name's hue and wave) into the top `h` rows of `s`, only where `s` is drawn.
fn art_top(s: &mut Surf, art: &Art, h: i32, mono: usize) {
    let mut a = Surf::clear_new(s.w, h as usize);
    art.draw(&mut a, h, mono);
    for y in 0..h as usize {
        for x in 0..s.w {
            let p = (y * s.w + x) * 4;
            if s.px[p + 3] > 0 {
                s.px[p..p + 3].copy_from_slice(&a.px[p..p + 3]);
            }
        }
    }
}

/// (u3) A card's colour: the hub's for the firmware, else its art's hue.
fn accent(e: Option<&hub::Entry>, art: &Art) -> gfx::Rgb {
    e.and_then(|e| e.color).unwrap_or_else(|| gfx::hsv(art.hue(), 0.5, 0.92))
}

/// (u3) The cache name of a hub entry's picture: its id (letters, digits, - and _) and the
/// commit the hub read it at.
fn hub_pic_name(e: &hub::Entry) -> String {
    let id: String = e.id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).take(60).collect();
    let sha: String = e.fmsha.chars().take(12).collect();
    format!("{id}-{}", if sha.is_empty() { "0" } else { &sha })
}

/// (u3) Where a hub entry's picture comes from, if it has one.
fn hub_src(picker: &Picker, e: &hub::Entry) -> Option<(String, pics::Src)> {
    let path = e.image.clone()?;
    if e.repo.is_empty() {
        return None;
    }
    let name = hub_pic_name(e);
    Some((format!("H{name}"), pics::Src::Hub { repo: e.repo.clone(), path, dir: picker.hub.dir().join("pics"), name, net: picker.hub.net() }))
}

/// (u3) The first of `keys` (best first) whose picture is ready; the first not yet tried is
/// asked for, and none after it is shown meanwhile (so a card does not change twice).
fn first_pic(keys: Vec<(String, pics::Src)>) -> Option<(String, Arc<pics::Pic>)> {
    for (key, src) in keys {
        if let Some(p) = pics::get(&key) {
            return Some((key, p));
        }
        if pics::failed(&key) {
            continue;
        }
        pics::want(&key, src);
        return None;
    }
    None
}

/// (u3) A local firmware's picture, best first: its own screen as last left here, then the hub's
/// picture of it.
fn local_pic(picker: &Picker, index: usize) -> Option<(String, Arc<pics::Pic>)> {
    let l = &picker.locals[index];
    let mut keys: Vec<(String, pics::Src)> = Vec::new();
    if l.screen.is_some() {
        keys.push((format!("S{}", l.sha), pics::Src::Screen(picker.saves.join(format!("{}.screen", l.sha)))));
    }
    if let Some(e) = &l.hub {
        keys.extend(hub_src(picker, e));
    }
    first_pic(keys)
}

/// (u3) A hub entry's picture: the hub's, then the firmware's screen if it ran here (a missing
/// screen file fails once and is not looked for again, so no frame asks the file system).
fn hub_pic(picker: &Picker, e: &hub::Entry) -> Option<(String, Arc<pics::Pic>)> {
    let mut keys: Vec<(String, pics::Src)> = hub_src(picker, e).into_iter().collect();
    keys.push((format!("S{}", e.sha256), pics::Src::Screen(picker.saves.join(format!("{}.screen", e.sha256)))));
    first_pic(keys)
}

const FACE_X: usize = 0;
const FACE_A: usize = 1;
const FACE_B: usize = 2;
const FACE_Y: usize = 3;

const CARD_W: u32 = 320;
const CARD_H: u32 = 500;
/// the picture's square on a card
const ART_H: i32 = 320;
const SMALL_W: u32 = 220;
const SMALL_H: u32 = 255;
const SMALL_ART: i32 = 130;
const PANEL_W: u32 = 760;
const PANEL_H: u32 = 520;
const CENTRE_Y: i32 = 324;
const GRID_Y: [i32; 2] = [106, 379];
/// the strip under the cards (version pills, dots, the notice)
const STRIP_Y: i32 = 576;
const STRIP_H: i32 = 132;

/// A texture drawn from a `Surf`, and what it was drawn from.
struct Tex<'r> {
    tex: Texture<'r>,
    sig: u64,
    used: u64,
}

fn hash_of(parts: &[&dyn std::fmt::Debug]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for p in parts {
        for b in format!("{p:?}").bytes() {
            h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
        }
    }
    h
}

/// (u2) Draws the picker. Every card, the header and footer and an open panel are drawn once into
/// a texture of their own (again only when what they show changes); a frame is copies of these
/// textures, so moving them (the carousel, a flip, the zoom) costs the CPU next to nothing while
/// firmwares boot behind the picker.
struct Gallery<'r> {
    creator: &'r sdl2::render::TextureCreator<sdl2::video::WindowContext>,
    chrome: Option<Tex<'r>>,
    strip: Option<Tex<'r>>,
    glow: Option<Texture<'r>>,
    frame: Option<Texture<'r>>,
    small_frame: Option<Texture<'r>>,
    plate: Option<Texture<'r>>,
    spinner: Option<Texture<'r>>,
    cards: std::collections::HashMap<String, Tex<'r>>,
    panel: Option<Tex<'r>>,
    /// frames composed, and their CPU time (this thread, ns): all, while something moved, longest
    frames: u32,
    moving_frames: u32,
    cpu: u64,
    cpu_moving: u64,
    cpu_max: u64,
    /// textures redrawn, their CPU time (ns), longest
    redraws: u32,
    redraw_cpu: u64,
    redraw_max: u64,
    presented: Instant,
    count: u64,
    /// (u3) since when HUB has been shown
    visit: Option<Instant>,
}

impl<'r> Gallery<'r> {
    fn new(creator: &'r sdl2::render::TextureCreator<sdl2::video::WindowContext>) -> Gallery<'r> {
        Gallery {
            creator,
            chrome: None,
            strip: None,
            glow: None,
            frame: None,
            small_frame: None,
            plate: None,
            spinner: None,
            cards: std::collections::HashMap::new(),
            panel: None,
            frames: 0,
            moving_frames: 0,
            cpu: 0,
            cpu_moving: 0,
            cpu_max: 0,
            redraws: 0,
            redraw_cpu: 0,
            redraw_max: 0,
            presented: Instant::now() - Duration::from_secs(10),
            count: 0,
            visit: None,
        }
    }

    /// A texture of a `Surf` (blended, smoothed when scaled).
    fn upload(&self, s: &Surf) -> Result<Texture<'r>, String> {
        let was = sdl2::hint::get("SDL_RENDER_SCALE_QUALITY");
        sdl2::hint::set("SDL_RENDER_SCALE_QUALITY", "1");
        let made = self.creator.create_texture_streaming(PixelFormatEnum::RGBA32, s.w as u32, s.h as u32).map_err(|e| e.to_string());
        sdl2::hint::set("SDL_RENDER_SCALE_QUALITY", was.as_deref().unwrap_or("0"));
        let mut tex = made?;
        tex.set_blend_mode(sdl2::render::BlendMode::Blend);
        tex.update(None, &s.px, s.w * 4).map_err(|e| e.to_string())?;
        Ok(tex)
    }

    /// Redraw `slot` with `draw` if `sig` differs from what it shows.
    fn keep(&mut self, which: Option<&str>, sig: u64, w: u32, h: u32, draw: impl FnOnce(&mut Surf)) -> Result<bool, String> {
        let have = match which {
            Some(key) => self.cards.get(key).map(|t| t.sig),
            None => self.panel.as_ref().map(|t| t.sig),
        };
        self.count += 1;
        if have == Some(sig) {
            if let Some(t) = which.and_then(|k| self.cards.get_mut(k)) {
                t.used = self.count;
            }
            return Ok(false);
        }
        let t0 = diag::thread_cpu_ns();
        let mut s = Surf::clear_new(w as usize, h as usize);
        draw(&mut s);
        let fresh = match which.and_then(|k| self.cards.remove(k)).or_else(|| if which.is_none() { self.panel.take() } else { None }) {
            Some(mut old) if old.tex.query().width == w && old.tex.query().height == h => {
                old.tex.update(None, &s.px, s.w * 4).map_err(|e| e.to_string())?;
                old.tex
            }
            _ => self.upload(&s)?,
        };
        let t = Tex { tex: fresh, sig, used: self.count };
        match which {
            Some(key) => {
                self.cards.insert(key.to_string(), t);
            }
            None => self.panel = Some(t),
        }
        let took = diag::thread_cpu_ns().saturating_sub(t0);
        (self.redraws, self.redraw_cpu, self.redraw_max) = (self.redraws + 1, self.redraw_cpu + took, self.redraw_max.max(took));
        Ok(true)
    }

    fn statics(&mut self) -> Result<(), String> {
        if self.glow.is_some() {
            return Ok(());
        }
        // a soft round light (tinted with the card's colour when copied)
        let mut g = Surf::clear_new(128, 96);
        for y in 0..96 {
            for x in 0..128 {
                let (dx, dy) = ((x as f32 - 64.0) / 64.0, (y as f32 - 40.0) / 56.0);
                let a = (1.0 - (dx * dx + dy * dy).sqrt()).max(0.0);
                g.blend(x, y, [255, 255, 255], (a * a * 255.0) as u32);
            }
        }
        self.glow = Some(self.upload(&g)?);
        // the selection's outline: white, tinted when copied
        let outline = |w: u32, h: u32, r: i32| {
            let mut s = Surf::clear_new(w as usize, h as usize);
            s.rrect(0, 0, w as i32, h as i32, r, [255, 255, 255], 255);
            // (the inside cut out again)
            let mut inner = Surf::clear_new(w as usize, h as usize);
            inner.rrect(3, 3, w as i32 - 6, h as i32 - 6, r - 2, [255, 255, 255], 255);
            for (p, q) in s.px.chunks_exact_mut(4).zip(inner.px.chunks_exact(4)) {
                p[3] = (p[3] as u32 * (255 - q[3] as u32) / 255) as u8;
            }
            s
        };
        self.frame = Some(self.upload(&outline(CARD_W + 8, CARD_H + 8, 18))?);
        self.small_frame = Some(self.upload(&outline(SMALL_W + 8, SMALL_H + 8, 16))?);
        let mut p = Surf::clear_new(CARD_W as usize, CARD_H as usize);
        p.rrect(0, 0, CARD_W as i32, CARD_H as i32, 14, hc::LINE, 255);
        p.rrect(1, 1, CARD_W as i32 - 2, CARD_H as i32 - 2, 13, hc::PANEL2, 255);
        self.plate = Some(self.upload(&p)?);
        let mut sp = Surf::clear_new(72, 72);
        for i in 0..40 {
            let a = i as f32 / 40.0 * std::f32::consts::TAU * 0.8;
            sp.dot(36.0 + 28.0 * a.cos(), 36.0 + 28.0 * a.sin(), 4.0, hc::CYAN, 80 + i * 4);
        }
        self.spinner = Some(self.upload(&sp)?);
        Ok(())
    }

    /// The card of local package `index`, the hub's way: the picture (its own screen, the hub's,
    /// or the art), a line of the firmware's colour, chips, name and version, maker, tags, what
    /// it is.
    fn local_card(&mut self, picker: &Picker, index: usize, versions: usize) -> Result<String, String> {
        let l = &picker.locals[index];
        let key = format!("L{}", l.sha);
        let status = picker.pre.status(index);
        let run = picker.runs.get(&l.sha).map(|r| (r.ok, r.speed, r.note.clone()));
        let pic = local_pic(picker, index);
        let sig = hash_of(&[&l.name, &status, &l.save, &run, &l.update, &l.withdrawn, &versions, &l.hub.as_ref().map(|e| (&e.author, &e.version, &e.color)), &pic.as_ref().map(|p| &p.0), &l.screen]);
        let (title, version) = match &l.hub {
            Some(e) => (e.name.clone(), format!("v{}", e.version.trim_start_matches(['v', 'V']))),
            None => split_version(&l.name),
        };
        let art = Art::of(&family_key(&l.name, l.hub.as_deref()), &title);
        let colour = accent(l.hub.as_deref(), &art);
        let by = match &l.hub {
            Some(e) => match &e.lic {
                Some(lic) => format!("by {} \u{b7} {lic}", e.author),
                None => format!("by {}", e.author),
            },
            None => "local file".to_string(),
        };
        let kind = l.hub.as_ref().map_or("local".to_string(), |e| e.kind.clone());
        let what = match &l.hub {
            _ if l.withdrawn => "Downloaded from the hub, whose list no longer has this firmware.".to_string(),
            Some(e) => e.what.clone(),
            None => format!("{} - a file the hub's list does not have.", l.file),
        };
        let (save, update, withdrawn) = (l.save, l.update.clone(), l.withdrawn);
        let run_tag = match &run {
            Some((true, speed, _)) => (format!("{:.2}x", *speed as f64 / 100.0), if *speed >= 95 { hc::OK } else { hc::WARN }),
            Some((false, _, _)) => ("does not run".to_string(), hc::RED),
            None => ("not tried".to_string(), hc::DIM),
        };
        self.keep(Some(&key), sig, CARD_W, CARD_H, |s| {
            let (w, h) = (CARD_W as i32, CARD_H as i32);
            s.rrect(0, 0, w, h, 14, hc::LINE, 255);
            s.rrect(1, 1, w - 2, h - 2, 13, hc::PANEL, 255);
            match &pic {
                Some((_, p)) => picture(s, 0, 0, w, ART_H, p),
                None => art_top(s, &art, ART_H, gfx::MONO),
            }
            s.rect(0, ART_H, w, 3, colour);
            // chips: the kind, and where it stands
            chip(s, 12, 12, &kind, hc::FG);
            let (word, c) = if withdrawn {
                ("withdrawn".to_string(), hc::RED)
            } else if let Some(v) = &update {
                (format!("update {v}"), hc::PINK)
            } else {
                match status {
                    "ready" => ("ready".to_string(), hc::OK),
                    "booting" => ("booting".to_string(), hc::WARN),
                    _ => (String::new(), hc::FG),
                }
            };
            if !word.is_empty() {
                let cw = gfx::tw(gfx::S16, &word.to_uppercase()) + 14;
                chip(s, w - 12 - cw, 12, &word, c);
            }
            let y = ART_H + 12;
            let tw = gfx::tw(gfx::B34, &title).min(w - 36);
            s.txt(18, y, gfx::B34, hc::FG, &gfx::fit_px(gfx::B34, &title, w - 36));
            if !version.is_empty() && tw + 12 + gfx::tw(gfx::S20, &version) <= w - 36 {
                s.txt(18 + tw + 10, y + 13, gfx::S20, hc::DIM, &version);
            }
            s.txt(18, y + 46, gfx::S20, hc::DIM, &gfx::fit_px(gfx::S20, &by, w - 36));
            let y = y + 80;
            let save_word = save.map_or("no save".to_string(), |t| format!("save {}", day_month(t)));
            let mut x = tag(s, 18, y, &save_word, if save.is_some() { hc::BLUE } else { hc::DIM });
            x = tag(s, x + 6, y, &run_tag.0, run_tag.1);
            if versions > 1 {
                let more = format!("+{} version{}", versions - 1, if versions > 2 { "s" } else { "" });
                if x + 6 + gfx::tw(gfx::S16, &more) + 18 <= w - 12 {
                    tag(s, x + 6, y, &more, hc::BEIGE);
                }
            }
            for (i, line) in gfx::wrap_px(gfx::S16, &what, w - 36, 2).iter().enumerate() {
                s.txt(18, y + 36 + 21 * i as i32, gfx::S16, hc::TEXT, line);
            }
        })?;
        Ok(key)
    }

    /// The card of a hub entry (smaller), the hub's way: the picture, chips, name, maker and
    /// kind, a tag, a download's bar.
    fn hub_card(&mut self, picker: &Picker, e: &hub::Entry, download: Option<(u64, u64)>) -> Result<String, String> {
        let key = format!("H{}\t{}", e.id, e.version);
        let here = picker.locals.iter().any(|l| l.sha == e.sha256);
        let older = !here && picker.locals.iter().any(|l| l.hub.as_ref().is_some_and(|h| h.id == e.id));
        let fresh = e.date.as_str() >= ymd(now_unix().saturating_sub(14 * 86_400)).as_str();
        let pct = download.map(|(got, total)| (got.min(total) * 100 / total.max(1)) as u32);
        let pic = hub_pic(picker, e);
        let sig = hash_of(&[&e.name, &e.version, &here, &older, &fresh, &pct, &e.lic, &e.link_only, &e.color, &pic.as_ref().map(|p| &p.0)]);
        let art = Art::of(&family_key(&e.name, Some(e)), &e.name);
        let colour = accent(Some(e), &art);
        let (name, by) = (e.name.clone(), format!("by {} \u{b7} v{}", e.author, e.version.trim_start_matches(['v', 'V'])));
        let state = if here {
            Some(("installed".to_string(), hc::OK))
        } else if older {
            Some((format!("update {}", e.version), hc::PINK))
        } else if e.beta {
            Some(("beta".to_string(), hc::ORANGE))
        } else if fresh {
            Some(("new".to_string(), hc::PINK))
        } else {
            None
        };
        let (tag_word, tag_c) = if e.link_only {
            ("maker's site".to_string(), hc::BEIGE)
        } else if e.not_here().is_some() {
            ("not here".to_string(), hc::RED)
        } else {
            (e.lic.clone().unwrap_or_default(), hc::DIM)
        };
        let kind = e.kind.clone();
        self.keep(Some(&key), sig, SMALL_W, SMALL_H, |s| {
            let (w, h) = (SMALL_W as i32, SMALL_H as i32);
            s.rrect(0, 0, w, h, 12, hc::LINE, 255);
            s.rrect(1, 1, w - 2, h - 2, 11, hc::PANEL, 255);
            match &pic {
                Some((_, p)) => picture(s, 0, 0, w, SMALL_ART, p),
                None => art_top(s, &art, SMALL_ART, gfx::B44),
            }
            s.rect(0, SMALL_ART, w, 3, colour);
            if !kind.is_empty() {
                chip(s, 8, 8, &gfx::fit_px(gfx::S16, &kind, 110), hc::FG);
            }
            if let Some((word, c)) = &state {
                let word = gfx::fit_px(gfx::S16, word, 90);
                let cw = gfx::tw(gfx::S16, &word.to_uppercase()) + 14;
                chip(s, w - 8 - cw, 8, &word, *c);
            }
            s.txt(12, SMALL_ART + 10, gfx::B22, hc::FG, &gfx::fit_px(gfx::B22, &name, w - 24));
            s.txt(12, SMALL_ART + 40, gfx::S16, hc::DIM, &gfx::fit_px(gfx::S16, &by, w - 24));
            let y = SMALL_ART + 68;
            if !tag_word.is_empty() {
                tag(s, 12, y, &gfx::fit_px(gfx::S16, &tag_word, w - 48), tag_c);
            }
            if let Some(pct) = pct {
                s.txt(12, y + 28, gfx::S16, hc::OK, &format!("downloading {pct} %"));
                s.rrect(12, h - 14, w - 24, 6, 3, hc::PANEL2, 255);
                s.rrect(12, h - 14, ((w - 24) * pct as i32 / 100).max(6), 6, 3, hc::OK, 255);
            }
        })?;
        Ok(key)
    }

    /// The header, the version pills and dots, the notice and the footer: one full-screen
    /// texture, transparent where the cards are.
    fn chrome(&mut self, menu: &Menu, picker: &Picker, hub: &hub::View) -> Result<(), String> {
        let booting = (0..picker.packages.len()).filter(|&i| picker.pre.status(i) == "booting").count();
        let versions: Vec<String> = match menu.groups.get(menu.fam) {
            Some(g) => g.iter().map(|&i| version_label(picker, i)).collect(),
            None => Vec::new(),
        };
        let waiting = match menu.view {
            View::Waiting { index, .. } => Some(picker.locals[index].name.clone()),
            _ => None,
        };
        let downloading = hub.download.is_some();
        let w = SCREEN_W as i32;
        // the header and footer (and HUB's fixed lines): change with the tab and states
        let sig = hash_of(&[&(menu.tab as u8), &menu.groups.is_empty(), &booting, &picker.packages.len(), &hub.busy, &hub.offline, &hub.age.map(|a| a / 3600), &menu.sort, &menu.rows.len(), &downloading, &(hub.offline && menu.notice.is_empty()).then(|| hub.status.clone())]);
        if !self.chrome.as_ref().is_some_and(|c| c.sig == sig) {
            let t0 = diag::thread_cpu_ns();
            let mut s = Surf::clear_new(SCREEN_W as usize, SCREEN_H as usize);
            s.txt(28, 22, gfx::PX24, hc::FG, "FM-1");
            let mut x = 150;
            for (label, tab) in [("LOCAL", Tab::Local), ("HUB", Tab::Hub)] {
                let on = tab == menu.tab;
                // (the hub's tabs: pixel capitals, the chosen one in cyan)
                let pw = gfx::tw(gfx::PX16, label) + 24;
                if on {
                    s.rrect(x, 22, pw, 30, 15, hc::CYAN, 255);
                } else {
                    s.rrect(x, 22, pw, 30, 15, hc::LINE, 255);
                    s.rrect(x + 1, 23, pw - 2, 28, 14, hc::PANEL2, 255);
                }
                s.txt(x + 12, 29, gfx::PX16, if on { hc::BG } else { hc::DIM }, label);
                x += pw + 10;
            }
            x = keycap(&mut s, x + 6, 36, "L1");
            keycap(&mut s, x, 36, "R1");
            let right = |s: &mut Surf, y: i32, size: usize, c: gfx::Rgb, text: &str| {
                s.txt(w - 28 - gfx::tw(size, text), y, size, c, text);
            };
            match menu.tab {
                Tab::Local => {
                    let n = picker.packages.len();
                    let mut text = format!("{n} firmware{}", if n == 1 { "" } else { "s" });
                    if booting > 0 {
                        text += &format!(" \u{b7} {booting} booting");
                    }
                    right(&mut s, 30, gfx::S20, gfx::DIM, &text);
                    if menu.groups.is_empty() {
                        // no firmware yet: one card that says where they come from
                        let (cw, ch) = (CARD_W as i32 + 120, 220);
                        let (x0, y0) = ((w - cw) / 2, CENTRE_Y - ch / 2);
                        s.rrect(x0, y0, cw, ch, 14, hc::LINE, 255);
                        s.rrect(x0 + 1, y0 + 1, cw - 2, ch - 2, 13, hc::PANEL, 255);
                        s.rect(x0 + 14, y0 + 1, cw - 28, 4, hc::CYAN);
                        s.txt(x0 + 28, y0 + 34, gfx::PX24, hc::FG, "NO FIRMWARE YET");
                        for (i, line) in gfx::wrap_px(gfx::S20, "Copy .fwsc files into fm1/firmware/ on the SD card, or press R1 for the HUB: The Firmware Hub's list of FM-1 firmwares to download.", cw - 56, 6).iter().enumerate() {
                            s.txt(x0 + 28, y0 + 86 + 28 * i as i32, gfx::S20, gfx::DIM, line);
                        }
                    }
                    hints(&mut s, 708, &[(Hint::Face(FACE_A), "Play"), (Hint::Pad, "Browse"), (Hint::Face(FACE_Y), "Info"), (Hint::Face(FACE_X), "Delete"), (Hint::Key("R1"), "Hub"), (Hint::Face(FACE_B), "Exit")]);
                }
                Tab::Hub => {
                    let (text, c) = if hub.busy {
                        ("reading the list...".to_string(), gfx::AMBER)
                    } else {
                        let age = match hub.age {
                            None => "no list here yet".to_string(),
                            Some(a) if a < 3600 => "hub list under an hour old".to_string(),
                            Some(a) if a < 172_800 => format!("hub list {} h old", a / 3600),
                            Some(a) => format!("hub list {} days old", a / 86_400),
                        };
                        (age, gfx::DIM)
                    };
                    right(&mut s, 30, gfx::S20, c, &text);
                    if hub.offline {
                        let pw = gfx::tw(gfx::S20, &text) + gfx::tw(gfx::S20, "OFFLINE") + 18 + 12;
                        pill(&mut s, w - 28 - pw, 26, gfx::S20, "OFFLINE", hc::RED, hc::BG);
                    }
                    let x = s.txt(34, 76, gfx::S20, gfx::FG, SORTS[menu.sort as usize]);
                    let x = icon(&mut s, x + 14, 88, Some(FACE_X));
                    s.txt(x, 76, gfx::S16, gfx::DIM, "sort");
                    if !menu.rows.is_empty() {
                        right(&mut s, 78, gfx::S16, gfx::DIM, &format!("{} FM-1 firmwares", menu.rows.len()));
                    } else {
                        s.txt(34, 200, gfx::PX24, hc::FG, "NO HUB LIST YET");
                        for (i, line) in gfx::wrap_px(gfx::S20, &format!("START reads it from The Firmware Hub (needs Wi-Fi). {}", hub.status), w - 80, 4).iter().enumerate() {
                            s.txt(34, 244 + 26 * i as i32, gfx::S20, gfx::DIM, line);
                        }
                    }
                    // (the hub's rule: its name and address where the list is shown, the licence,
                    // and what was changed)
                    s.txt(34, 640, gfx::S16, gfx::DIM, "Firmware list: The Firmware Hub - https://thefirmwarehub.com \u{b7} licence CC BY 4.0");
                    s.txt(34, 660, gfx::S16, gfx::DIM, "Changed here: FM-1 firmwares only, texts cut to fit.");
                    let back = if downloading { "Cancel" } else { "Back" };
                    hints(&mut s, 708, &[(Hint::Face(FACE_A), "Download"), (Hint::Pad, "Move"), (Hint::Face(FACE_Y), "Info"), (Hint::Face(FACE_X), "Sort"), (Hint::Key("START"), "Read list"), (Hint::Face(FACE_B), back)]);
                }
            }
            let old = self.chrome.take();
            self.chrome = Some(self.refill(old, &s, sig)?);
            self.note_redraw(t0);
        }
        // the strip under the cards: version pills, the families' dots, the notice (changes with
        // every left/right, so it is small)
        let sig = hash_of(&[&(menu.tab as u8), &menu.fam, &menu.ver.get(menu.fam), &menu.groups.len(), &versions, &menu.notice, &waiting, &hub.offline]);
        if !self.strip.as_ref().is_some_and(|c| c.sig == sig) {
            let t0 = diag::thread_cpu_ns();
            let mut s = Surf::clear_new(SCREEN_W as usize, STRIP_H as usize);
            let y0 = STRIP_Y;
            match menu.tab {
                Tab::Local => {
                    if !versions.is_empty() {
                        // the versions of the family in front: up/down chooses
                        let sel = menu.ver.get(menu.fam).copied().unwrap_or(0);
                        let pills: Vec<(String, i32)> = versions
                            .iter()
                            .map(|v| {
                                let v = gfx::fit_px(gfx::S20, v, 200);
                                let pw = gfx::tw(gfx::S20, &v) + 18;
                                (v, pw)
                            })
                            .collect();
                        let head = if versions.len() > 1 { "version:" } else { "" };
                        let total: i32 = pills.iter().map(|p| p.1 + 8).sum::<i32>() + if versions.len() > 1 { 30 + gfx::tw(gfx::S20, head) + 12 } else { 0 };
                        let mut x = (w - total).max(20) / 2;
                        if versions.len() > 1 {
                            x = icon(&mut s, x, 598 - y0, None);
                            x = s.txt(x, 586 - y0, gfx::S20, hc::DIM, head) + 12;
                        }
                        for (i, (v, _)) in pills.iter().enumerate() {
                            if x > w - 60 {
                                break;
                            }
                            let on = i == sel;
                            x = pill(&mut s, x, 584 - y0, gfx::S20, v, if on { hc::CYAN } else { hc::PANEL2 }, if on { hc::BG } else { hc::DIM }) + 8;
                        }
                    }
                    let n = menu.groups.len();
                    if n > 1 {
                        let x0 = w / 2 - (n.min(24) as i32 * 22) / 2;
                        for i in 0..n.min(24) {
                            s.dot((x0 + 11 + 22 * i as i32) as f32, (638 - y0) as f32, if i == menu.fam { 6.0 } else { 4.5 }, if i == menu.fam { hc::CYAN } else { hc::OFF }, 255);
                        }
                    }
                    let notice = match &waiting {
                        Some(name) => format!("Starting {name} as soon as it has booted. B cancels."),
                        None => menu.notice.clone(),
                    };
                    for (i, line) in gfx::wrap_px(gfx::S20, &notice, w - 80, 2).iter().enumerate() {
                        s.txt((w - gfx::tw(gfx::S20, line)) / 2, 656 - y0 + 22 * i as i32, gfx::S20, hc::WARN, line);
                    }
                }
                Tab::Hub => {
                    let mut notice = menu.notice.clone();
                    if notice.is_empty() && hub.offline {
                        notice = hub.status.clone();
                    }
                    s.txt(34, 682 - y0, gfx::S16, gfx::AMBER, &gfx::fit_px(gfx::S16, &notice, w - 68));
                }
            }
            let old = self.strip.take();
            self.strip = Some(self.refill(old, &s, sig)?);
            self.note_redraw(t0);
        }
        Ok(())
    }

    /// `old` drawn again from `s` (a new texture if it has none or of another size).
    fn refill(&self, old: Option<Tex<'r>>, s: &Surf, sig: u64) -> Result<Tex<'r>, String> {
        match old {
            Some(mut c) if c.tex.query().width == s.w as u32 && c.tex.query().height == s.h as u32 => {
                c.tex.update(None, &s.px, s.w * 4).map_err(|e| e.to_string())?;
                c.sig = sig;
                Ok(c)
            }
            _ => Ok(Tex { tex: self.upload(s)?, sig, used: 0 }),
        }
    }

    fn note_redraw(&mut self, t0: u64) {
        let took = diag::thread_cpu_ns().saturating_sub(t0);
        (self.redraws, self.redraw_cpu, self.redraw_max) = (self.redraws + 1, self.redraw_cpu + took, self.redraw_max.max(took));
    }

    /// The panel over the cards for the open view (info, delete, carry-over, the coach hint).
    fn panel(&mut self, menu: &Menu, picker: &Picker) -> Result<Option<(u32, u32)>, String> {
        use hc::{DIM, FG, WARN as AMBER};
        let title: String;
        let mut rows: Vec<(gfx::Rgb, String)> = Vec::new();
        let mut keys: Vec<(Hint, &str)> = Vec::new();
        let mut art: Option<Art> = None;
        // (u3) the picture beside the title, and the line of colour along the top
        let mut pic: Option<(String, Arc<pics::Pic>)> = None;
        let mut colour = hc::CYAN;
        let mut size = (PANEL_W, PANEL_H);
        let pairs = |pairs: &[(&str, String)]| -> Vec<(gfx::Rgb, String)> {
            let mut out = Vec::new();
            for (key, value) in pairs.iter().filter(|p| !p.1.is_empty()) {
                for (i, line) in gfx::wrap_px(gfx::S20, value, PANEL_W as i32 - 200, 5).into_iter().enumerate() {
                    out.push((if *key == "!" { AMBER } else { FG }, format!("{}\t{line}", if i == 0 && *key != "!" { key } else { "" })));
                }
            }
            out
        };
        let hub_lines = |e: &hub::Entry| {
            vec![
                ("by", e.author.clone()),
                ("version", format!("{} of {}{}", e.version, e.date, if e.beta { " (beta)" } else { "" })),
                ("licence", e.lic.clone().unwrap_or_else(|| "none stated".into())),
                ("kind", format!("{}; flash chip: {}{}", e.kind, e.chip, if e.chip == "old" { " (never put it on an FM-1 with the newer chip)" } else { "" })),
                ("about", e.what.clone()),
                ("source", if e.repo.is_empty() { e.site.clone() } else { format!("https://github.com/{}", e.repo) }),
                ("site", if e.site.contains(&e.repo) && !e.repo.is_empty() { String::new() } else { e.site.clone() }),
                ("sha256", e.sha256.clone()),
            ]
        };
        match &menu.view {
            View::List | View::Waiting { .. } => return Ok(None),
            View::Coach => {
                title = "Playing the FM-1 on the Brick".into();
                for (key, text) in [
                    ("L2", "Hold it for the FM-1's function buttons: Y X B A are EDIT ENV FX LFO, L1 R1 ARP SEQ, START REC, SELECT SAVE. A button stays down while you hold it, even after L2 is let go."),
                    ("R2", "Hold it for the knobs: the face buttons pick KNOB1-4, up/down turns. R2 while holding a function button latches it; a tap on L2 lets go of all latches."),
                    ("MENU", "The port menu: help, change buttons, play/navigate, back to the firmwares, quit. If MENU does not reach the port: L2+R2+START."),
                    ("F1", "Back to the firmwares, saved first. F2 latches the function button you hold."),
                ] {
                    for (i, line) in gfx::wrap_px(gfx::S20, text, PANEL_W as i32 - 200, 4).into_iter().enumerate() {
                        rows.push((FG, format!("{}\t{line}", if i == 0 { key } else { "" })));
                    }
                    rows.push((FG, String::new()));
                }
                rows.push((DIM, "\tHolding L2 or R2 a moment shows what every button does.".into()));
                keys.push((Hint::Face(FACE_A), "Got it"));
            }
            View::Info if menu.tab == Tab::Local => {
                let Some(index) = menu.chosen() else { return Ok(None) };
                let l = &picker.locals[index];
                let run = picker.runs.get(&l.sha);
                let mut p = vec![
                    ("file", format!("{} ({} KB)", l.file, l.size.div_ceil(1024))),
                    ("save", l.save.map_or("none".into(), |t| format!("of {} (UTC)", ymd(t)))),
                    ("here", match run {
                        Some(r) if r.ok => format!("ran at {:.2}x real time on {}", r.speed as f64 / 100.0, ymd(r.when)),
                        Some(r) => format!("does not run ({}), tried {}", r.note, ymd(r.when)),
                        None => "not tried yet".into(),
                    }),
                ];
                match &l.hub {
                    Some(e) => {
                        p.extend(hub_lines(e));
                        if let Some(v) = &l.update {
                            p.push(("!", format!("The hub lists version {v}: get it in the HUB tab.")));
                        }
                    }
                    None => p.push(("sha256", l.sha.clone())),
                }
                if l.withdrawn {
                    p.push(("!", "The hub no longer lists this firmware. X deletes it.".into()));
                }
                title = l.name.clone();
                rows = pairs(&p);
                let a = Art::of(&family_key(&l.name, l.hub.as_deref()), &l.hub.as_ref().map_or(l.name.clone(), |e| e.name.clone()));
                colour = accent(l.hub.as_deref(), &a);
                art = Some(a);
                pic = local_pic(picker, index);
                keys.push((Hint::Face(FACE_B), "Back"));
            }
            View::Info => {
                let Some(e) = menu.hub_entry() else { return Ok(None) };
                let mut p = hub_lines(e);
                p.push(("size", format!("{} KB", e.size.div_ceil(1024))));
                p.push(("here", match picker.runs.get(&e.sha256) {
                    Some(_) => picker.runs.word(&e.sha256),
                    None => "untested in this emulator".into(),
                }));
                if let Some(why) = e.not_here() {
                    p.push(("!", format!("Not downloadable here: {why}.")));
                }
                if !e.notice.is_empty() {
                    p.push(("note", e.notice.clone()));
                }
                title = format!("{} {}", e.name, e.version);
                rows = pairs(&p);
                let a = Art::of(&family_key(&e.name, Some(e)), &e.name);
                colour = accent(Some(e), &a);
                art = Some(a);
                pic = hub_pic(picker, e);
                keys.push((Hint::Face(FACE_B), "Back"));
            }
            View::Delete => {
                let Some(index) = menu.chosen() else { return Ok(None) };
                let l = &picker.locals[index];
                title = format!("Delete {}?", l.name);
                rows = pairs(&[("file", l.file.clone()), ("save", if l.save.is_some() { "kept for now: asked about next".into() } else { "none".into() })]);
                keys.extend([(Hint::Face(FACE_A), "Delete"), (Hint::Face(FACE_B), "Keep")]);
                size.1 = 300;
            }
            View::DeleteSave { name, save } => {
                let when = fs::metadata(save).ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(String::new(), |d| ymd(d.as_secs()));
                title = "Delete its save too?".into();
                rows = pairs(&[("save", format!("of {when}: what you stored in {name} (presets, songs), and its button layout")), ("!", "A deleted save cannot be brought back.".to_string())]);
                keys.extend([(Hint::Face(FACE_Y), "Delete the save"), (Hint::Face(FACE_B), "Keep it")]);
                size.1 = 300;
            }
            View::Carry { index, from, sel } => {
                let name = picker.locals.get(*index).map_or(String::new(), |l| l.name.clone());
                let c = &from[*sel];
                title = format!("Take presets from {}?", c.name);
                rows.push((FG, gfx::fit_px(gfx::S20, &format!("{name} has no save yet. A real FM-1 keeps its presets"), PANEL_W as i32 - 60)));
                rows.push((FG, "when the firmware is updated. The other save is copied, not changed.".into()));
                rows.push((FG, String::new()));
                for (i, c) in from.iter().enumerate().take(5) {
                    let line = format!("{} {}, save of {}{}", if i == *sel { ">" } else { " " }, c.name, day_month(c.when), if c.here { "" } else { " (firmware deleted)" });
                    rows.push((if i == *sel { AMBER } else { DIM }, line));
                }
                let a = Art::of(&family_key(&c.name, None), &c.name);
                colour = accent(None, &a);
                art = Some(a);
                keys.extend([(Hint::Face(FACE_A), "Take them"), (Hint::Face(FACE_B), "Start empty")]);
                if from.len() > 1 {
                    keys.push((Hint::Pad, "Choose"));
                }
                size.1 = 330;
            }
        }
        if !matches!(menu.view, View::Coach) {
            size.1 = size.1.min((98 + 25 * rows.len() as u32 + 90).max(300));
        }
        let sig = hash_of(&[&title, &rows, &size, &keys.iter().map(|k| k.1).collect::<Vec<_>>(), &pic.as_ref().map(|p| &p.0), &colour]);
        self.keep(None, sig, size.0, size.1, |s| {
            let (w, h) = (size.0 as i32, size.1 as i32);
            // (the hub's dialog: its panel, a line round it, the firmware's colour along the top)
            s.rrect(0, 0, w, h, 16, colour, 255);
            s.rrect(0, 4, w, h - 4, 16, hc::LINE, 255);
            s.rrect(1, 5, w - 2, h - 6, 15, hc::PANEL, 255);
            let mut tx = 30;
            if let Some((_, p)) = &pic {
                let mut m = Surf::clear_new(64, 64);
                m.rrect(0, 0, 64, 64, 10, [255, 255, 255], 255);
                picture(&mut m, 0, 0, 64, 64, p);
                for y in 0..64 {
                    for x in 0..64 {
                        let i = (y * 64 + x) * 4;
                        if m.px[i + 3] > 0 {
                            s.blend(24 + x as i32, 20 + y as i32, [m.px[i], m.px[i + 1], m.px[i + 2]], m.px[i + 3] as u32);
                        }
                    }
                }
                tx = 104;
            } else if let Some(art) = &art {
                // (a small swatch of the card's art beside the title)
                let mut a = Surf::clear_new(64, 64);
                Art { seed: art.seed, mono: String::new() }.draw(&mut a, 64, gfx::S26);
                let mut m = Surf::clear_new(64, 64);
                m.rrect(0, 0, 64, 64, 12, [255, 255, 255], 255);
                for y in 0..64 {
                    for x in 0..64 {
                        let p = (y * 64 + x) * 4;
                        if m.px[p + 3] > 0 {
                            let c = [a.px[p], a.px[p + 1], a.px[p + 2]];
                            s.blend(24 + x as i32, 20 + y as i32, c, m.px[p + 3] as u32);
                        }
                    }
                }
                s.txt(24 + 32 - gfx::tw(gfx::S26, &art.mono) / 2, 20 + 16, gfx::S26, [246, 250, 248], &art.mono);
                tx = 104;
            }
            s.txt(tx, 30, gfx::B34, FG, &gfx::fit_px(gfx::B34, &title, w - tx - 24));
            let mut y = 98;
            for (c, line) in &rows {
                if y > h - 76 {
                    break;
                }
                match line.split_once('\t') {
                    Some((key, rest)) => {
                        s.txt(30, y, gfx::S20, gfx::DIM, key);
                        s.txt(150, y, gfx::S20, *c, rest);
                    }
                    None => {
                        s.txt(30, y, gfx::S20, *c, line);
                    }
                }
                y += 25;
            }
            let mut x = 30;
            for (hint, word) in &keys {
                x = match hint {
                    Hint::Face(i) => icon(s, x, h - 34, Some(*i)),
                    Hint::Pad => icon(s, x, h - 34, None),
                    Hint::Key(k) => keycap(s, x, h - 34, k),
                };
                x = s.txt(x + 4, h - 47, gfx::S20, FG, word) + 28;
            }
        })?;
        Ok(Some(size))
    }

    /// Draw (textures that changed) and compose a frame if something changed or moves, or a
    /// second has passed. `shot`: (testing) write the frame to this BMP file.
    fn frame(&mut self, canvas: &mut WindowCanvas, menu: &Menu, picker: &mut Picker, shot: Option<&str>) -> Result<(), String> {
        let now = Instant::now();
        let t0 = diag::thread_cpu_ns();
        let redraws = self.redraws;
        self.statics()?;
        let hub = picker.hub.view();
        self.hub_visit(menu.tab == Tab::Hub);
        self.chrome(menu, picker, &hub)?;
        let panel = self.panel(menu, picker)?;
        let moving = menu.moving(now);
        // what is shown: (texture key, x, y, w, h, colour, alpha)
        let mut shown: Vec<(String, Rect, u8)> = Vec::new();
        let mut plates: Vec<(Rect, u8)> = Vec::new();
        let mut frame_at: Option<(Rect, bool)> = None;
        let mut tint: Option<gfx::Rgb> = None;
        let mut spin_at: Option<Rect> = None;
        match menu.tab {
            Tab::Local if menu.groups.is_empty() => {}
            Tab::Local => {
                let place = menu.place(now);
                let zoom = menu.zoom.map(|(_, at)| ease(progress(at, ZOOM, now)));
                let flip = if matches!(menu.view, View::Info | View::Delete | View::DeleteSave { .. }) { progress(menu.flip, FLIP, now) } else { 1.0 };
                let mut order: Vec<usize> = (0..menu.groups.len()).filter(|&g| (g as f32 - place).abs() < 2.6).collect();
                order.sort_by(|a, b| (*b as f32 - place).abs().total_cmp(&(*a as f32 - place).abs()));
                for g in order {
                    let k = g as f32 - place;
                    let near = k.abs().min(1.0);
                    let x = if k.abs() <= 1.0 { 512.0 + k * 330.0 } else { k.signum() * (330.0 + (k.abs() - 1.0) * 270.0) + 512.0 };
                    let scale = 1.0 - 0.22 * near;
                    let members = &menu.groups[g];
                    let v = menu.ver.get(g).copied().unwrap_or(0).min(members.len() - 1);
                    let key = self.local_card(picker, members[v], members.len())?;
                    let (mut w, mut h) = (CARD_W as f32 * scale, CARD_H as f32 * scale);
                    let (mut cx, mut cy) = (x, CENTRE_Y as f32);
                    let mut alpha = (255.0 - 120.0 * near) as u8;
                    if g == menu.fam {
                        let l = &picker.locals[members[v]];
                        tint = Some(accent(l.hub.as_deref(), &Art::of(&family_key(&l.name, l.hub.as_deref()), "")));
                        if let Some(z) = zoom {
                            // into the LCD's place (the left 768 x 768)
                            (cx, cy) = (cx + (384.0 - cx) * z, cy + (384.0 - cy) * z);
                            (w, h) = (w + (768.0 - w) * z, h + (768.0 - h) * z);
                        }
                        if matches!(menu.view, View::Info | View::Delete | View::DeleteSave { .. }) {
                            if flip >= 0.5 {
                                continue;
                            }
                            w *= (1.0 - flip * 2.0).max(0.02);
                        }
                        if near < 0.5 && zoom.is_none() {
                            frame_at = Some((Rect::new((cx - w / 2.0) as i32 - 4, (cy - h / 2.0) as i32 - 4, w as u32 + 8, h as u32 + 8), true));
                            if matches!(menu.view, View::Waiting { .. }) {
                                spin_at = Some(Rect::new(cx as i32 - 36, (cy - h / 2.0 + ART_H as f32 * scale / 2.0) as i32 - 36, 72, 72));
                            }
                        }
                    } else if zoom.is_some() {
                        alpha = (alpha as f32 * (1.0 - zoom.unwrap_or(0.0))) as u8;
                    }
                    if members.len() > 1 && zoom.is_none() {
                        for d in (1..members.len().min(3)).rev() {
                            let off = 10.0 * d as f32 * scale;
                            plates.push((Rect::new((cx - w / 2.0 + off) as i32, (cy - h / 2.0 - off) as i32, w as u32, h as u32), alpha));
                        }
                    }
                    shown.push((key, Rect::new((cx - w / 2.0) as i32, (cy - h / 2.0) as i32, w.max(1.0) as u32, h as u32), alpha));
                    // (a stack's plates go behind its own card)
                    let card = shown.pop().expect("card");
                    for (r, a) in plates.drain(..) {
                        shown.push((String::new(), r, a));
                    }
                    shown.push(card);
                }
            }
            Tab::Hub => {
                let row = menu.hsel / HUB_COLS;
                let first = row.saturating_sub(1) * HUB_COLS;
                let dl = hub.download.clone();
                for (slot, at) in (first..(first + 2 * HUB_COLS).min(menu.rows.len())).enumerate() {
                    let e = menu.rows[at].clone();
                    let progress = dl.as_ref().filter(|d| d.0 == format!("{} {}", e.name, e.version)).map(|d| (d.1, d.2));
                    let key = self.hub_card(picker, &e, progress)?;
                    let (x, y) = (34 + (slot % HUB_COLS) as i32 * 244, GRID_Y[slot / HUB_COLS]);
                    let r = Rect::new(x, y, SMALL_W, SMALL_H);
                    if at == menu.hsel {
                        frame_at = Some((Rect::new(x - 4, y - 4, SMALL_W + 8, SMALL_H + 8), false));
                        tint = Some(accent(Some(&e), &Art::of(&family_key(&e.name, Some(&e)), "")));
                    }
                    shown.push((key, r, 255));
                }
                // (the next row's pictures asked for now, so they are there when it is reached)
                for at in (first + 2 * HUB_COLS)..(first + 3 * HUB_COLS).min(menu.rows.len()) {
                    let _ = hub_pic(picker, &menu.rows[at]);
                }
            }
        }
        // (cards not shown for a while: dropped, so the textures do not pile up)
        if self.cards.len() > 40 {
            let keep: Vec<String> = shown.iter().map(|s| s.0.clone()).collect();
            let cut = self.count.saturating_sub(200);
            self.cards.retain(|k, t| keep.contains(k) || t.used > cut);
        }
        let changed = self.redraws != redraws;
        if !(changed || moving || shot.is_some() || self.presented.elapsed() >= Duration::from_secs(1)) {
            return Ok(());
        }
        // compose: background, the hue's light, cards, the header and footer, a panel
        canvas.set_draw_color(Color::RGB(hc::BG[0], hc::BG[1], hc::BG[2]));
        canvas.clear();
        if let (Some(glow), Some(c)) = (self.glow.as_mut(), tint) {
            glow.set_color_mod(c[0], c[1], c[2]);
            glow.set_alpha_mod(40);
            canvas.copy(glow, None, Rect::new(-160, -120, 1344, 900))?;
        }
        for (key, r, a) in &shown {
            if key.is_empty() {
                if let Some(p) = self.plate.as_mut() {
                    p.set_alpha_mod(*a);
                    canvas.copy(p, None, *r)?;
                }
            } else if let Some(t) = self.cards.get_mut(key) {
                let dim = if menu.tab == Tab::Local { *a } else { 255 };
                t.tex.set_color_mod(dim, dim, dim);
                t.tex.set_alpha_mod(if menu.zoom.is_some() { *a } else { 255 });
                canvas.copy(&t.tex, None, *r)?;
            }
        }
        if let Some((r, big)) = frame_at {
            if let Some(f) = if big { self.frame.as_mut() } else { self.small_frame.as_mut() } {
                f.set_color_mod(hc::CYAN[0], hc::CYAN[1], hc::CYAN[2]);
                canvas.copy(f, None, r)?;
            }
        }
        if let (Some(r), Some(sp)) = (spin_at, self.spinner.as_ref()) {
            let since = if let View::Waiting { since, .. } = menu.view { since } else { now };
            let turn = (now.saturating_duration_since(since).as_secs_f64() * 360.0) % 360.0;
            canvas.copy_ex(sp, None, r, turn, None, false, false)?;
        }
        if menu.zoom.is_none() {
            if let Some(c) = &self.chrome {
                canvas.copy(&c.tex, None, None)?;
            }
            if let Some(c) = &self.strip {
                canvas.copy(&c.tex, None, Rect::new(0, STRIP_Y, SCREEN_W, STRIP_H as u32))?;
            }
        }
        if let (Some((pw, ph)), Some(p)) = (panel, self.panel.as_ref()) {
            let carry = matches!(menu.view, View::Carry { .. });
            let t = progress(menu.flip, FLIP, now);
            let (cx, cy) = (512, if carry { 0 } else { CENTRE_Y });
            let r = if carry {
                // a sheet that slides up over the card
                let y = SCREEN_H as f32 - (ph as f32 + 100.0) * ease(t);
                Rect::new(cx - pw as i32 / 2, y as i32, pw, ph)
            } else if matches!(menu.view, View::Coach) {
                Rect::new(cx - pw as i32 / 2, cy - ph as i32 / 2 + 20, pw, ph)
            } else {
                // the card flips (its half), then the panel opens (the other half)
                let open = ((t - 0.5) * 2.0).clamp(0.0, 1.0);
                if open <= 0.0 && menu.tab == Tab::Local {
                    Rect::new(cx, cy, 1, 1)
                } else {
                    let o = if menu.tab == Tab::Local { ease(open) } else { ease(t) };
                    let w = (pw as f32 * o).max(2.0) as u32;
                    Rect::new(cx - w as i32 / 2, cy - ph as i32 / 2, w, ph)
                }
            };
            if r.width() > 1 {
                canvas.copy(&p.tex, None, r)?;
            }
        }
        if let Some(path) = shot {
            let px = canvas.read_pixels(None, PixelFormatEnum::RGBA32)?;
            let (w, h) = canvas.output_size()?;
            let s = Surf { w: w as usize, h: h as usize, px };
            eprintln!("Screenshot {path}: {:?}", gfx::bmp(Path::new(path), &s));
        }
        canvas.present();
        self.presented = Instant::now();
        let took = diag::thread_cpu_ns().saturating_sub(t0);
        if shot.is_some() {
            // (reading the frame back is testing's cost, not the picker's)
            return Ok(());
        }
        self.frames += 1;
        self.cpu += took;
        if moving && !changed {
            self.moving_frames += 1;
            self.cpu_moving += took;
            self.cpu_max = self.cpu_max.max(took);
        }
        Ok(())
    }

    /// (u3) A visit to HUB begins or ends: at its end, what its pictures took in the log.
    fn hub_visit(&mut self, on: bool) {
        match (on, self.visit) {
            (true, None) => {
                let _ = pics::take_stats();
                self.visit = Some(Instant::now());
            }
            (false, Some(since)) => {
                self.visit = None;
                let s = pics::take_stats();
                let ms = |t: Option<Instant>| t.map_or("-".to_string(), |t| t.saturating_duration_since(since).as_millis().to_string());
                eprintln!(
                    "Pics: HUB visit of {:.1} s: {} pictures asked for, {} from the cache here, {} fetched ({} KB), {} failed or not to be had; first asked at {} ms, last ready at {} ms",
                    since.elapsed().as_secs_f64(),
                    s.asked,
                    s.cached,
                    s.fetched,
                    s.bytes.div_ceil(1024),
                    s.failed,
                    ms(s.first),
                    ms(s.last)
                );
            }
            _ => {}
        }
    }

    /// For the log: what the frames cost.
    fn log(&mut self) {
        self.hub_visit(false);
        if self.frames == 0 {
            return;
        }
        let ms = |ns: u64, n: u32| ns as f64 / 1e6 / n.max(1) as f64;
        eprintln!(
            "Picker frames: {} composed, CPU {:.2} ms each; {} while only moving, CPU {:.2} ms each, longest {:.2} ms; {} texture redraws, CPU {:.2} ms each, longest {:.2} ms",
            self.frames,
            ms(self.cpu, self.frames),
            self.moving_frames,
            ms(self.cpu_moving, self.moving_frames),
            self.cpu_max as f64 / 1e6,
            self.redraws,
            ms(self.redraw_cpu, self.redraws),
            self.redraw_max as f64 / 1e6
        );
        (self.frames, self.cpu, self.moving_frames, self.cpu_moving, self.cpu_max, self.redraws, self.redraw_cpu, self.redraw_max) = (0, 0, 0, 0, 0, 0, 0, 0);
    }
}

/// (u2) The key a card's colours come from: its name without version words, so that the
/// versions of a firmware, here and on the hub, look alike.
fn family_key(name: &str, hub: Option<&hub::Entry>) -> String {
    hub.and_then(|e| name_stem(&e.name)).or_else(|| name_stem(name)).unwrap_or_else(|| name.to_lowercase())
}

/// (u2) What the version pills say of package `index`.
fn version_label(picker: &Picker, index: usize) -> String {
    let l = &picker.locals[index];
    match &l.hub {
        Some(e) => format!("v{}", e.version.trim_start_matches(['v', 'V'])),
        None => {
            let (_, v) = split_version(&l.name);
            if v.is_empty() { l.name.clone() } else { v }
        }
    }
}

/// The guest clock in MHz: FM1_MHZ (40..480), else the chip's 240.
fn guest_mhz() -> u64 {
    std::env::var("FM1_MHZ").ok().and_then(|v| v.parse::<u64>().ok()).filter(|&v| (40..=480).contains(&v)).unwrap_or(240)
}

/// Where a thread runs and how urgently.
#[derive(Clone, Copy)]
struct Tune {
    cpu: Option<usize>,
    nice: i32,
    rt: Option<i32>,
}

/// A thread of a firmware that runs: pinned to the CPU in `cpu_var`, its priority raised (Linux).
/// FM1_PIN=0 turns all of it off (None). FM1_NICE (default -10, 0: leave it) is the nice value;
/// FM1_RT=<1..99> puts the thread under SCHED_FIFO at that priority instead (a spinning thread
/// under FIFO keeps its core: use it only with the threads pinned to cores of their own).
fn tune_for(cpu_var: &str) -> Option<Tune> {
    if std::env::var("FM1_PIN").is_ok_and(|v| v == "0") {
        return None;
    }
    let cpu = std::env::var(cpu_var).ok().and_then(|v| v.parse::<usize>().ok());
    let nice = std::env::var("FM1_NICE").ok().and_then(|v| v.parse::<i32>().ok()).unwrap_or(-10);
    let rt = std::env::var("FM1_RT").ok().and_then(|v| v.parse::<i32>().ok()).filter(|p| (1..=99).contains(p));
    Some(Tune { cpu, nice, rt })
}

/// The threads of the second firmware booting behind the picker (`which` 0: its emulator thread,
/// 1: its core 1 worker): on the two lowest CPUs that are not the emulator's (FM1_EMU_CPU,
/// FM1_CORE1_CPU; unpinned if those are not set), where the picker's own threads run, and below
/// them: nice FM1_PREBOOT_NICE (default 10), never SCHED_FIFO.
fn tune_second(which: usize) -> Option<Tune> {
    let (emu, core1) = (tune_for("FM1_EMU_CPU")?, tune_for("FM1_CORE1_CPU")?);
    let n = thread::available_parallelism().map_or(1, |n| n.get());
    let cpu = (emu.cpu.is_some() || core1.cpu.is_some()).then(|| (0..n).filter(|c| Some(*c) != emu.cpu && Some(*c) != core1.cpu).nth(which)).flatten();
    let nice = std::env::var("FM1_PREBOOT_NICE").ok().and_then(|v| v.parse::<i32>().ok()).unwrap_or(10);
    Some(Tune { cpu, nice, rt: None })
}

/// Put the thread `tid` (0: the calling one) where `tune` says, and say so in the log. `reset`:
/// the thread was tuned before, so its nice value is set even if 0 and SCHED_FIFO is taken back.
fn apply_tune(name: &str, tid: i32, tune: Option<Tune>, reset: bool) {
    if let Some(t) = tune {
        eprintln!("Thread {name}: {}", os_tune(tid, t.cpu, t.nice, t.rt, reset));
    }
}

fn tune_thread(name: &str, cpu_var: &str) {
    apply_tune(name, 0, tune_for(cpu_var), false);
}

/// A machine dropped while the chosen one starts: its thread `tid` off the emulator's CPUs and at
/// the lowest priority for what is left of it (a firmware being decoded cannot be interrupted).
fn demote(tid: i32) {
    let (Some(emu), Some(core1)) = (tune_for("FM1_EMU_CPU"), tune_for("FM1_CORE1_CPU")) else { return };
    if tid == 0 || (emu.cpu.is_none() && core1.cpu.is_none()) {
        return;
    }
    let n = thread::available_parallelism().map_or(1, |n| n.get());
    let mask = (0..n.min(64)).filter(|c| Some(*c) != emu.cpu && Some(*c) != core1.cpu).fold(0u64, |m, c| m | 1 << c);
    if mask != 0 {
        os_demote(tid, mask);
    }
}

#[cfg(target_os = "linux")]
fn os_tid() -> i32 {
    extern "C" {
        fn gettid() -> i32;
    }
    // SAFETY: a plain system call
    unsafe { gettid() }
}

#[cfg(not(target_os = "linux"))]
fn os_tid() -> i32 {
    0
}

#[cfg(target_os = "linux")]
fn os_demote(tid: i32, mask: u64) {
    extern "C" {
        fn sched_setaffinity(pid: i32, size: usize, set: *const [u64; 16]) -> i32;
        fn setpriority(which: i32, who: u32, prio: i32) -> i32;
    }
    let mut set = [0u64; 16];
    set[0] = mask;
    // SAFETY: plain system calls with a valid pointer; a thread that is gone gives ESRCH
    unsafe {
        sched_setaffinity(tid, std::mem::size_of::<[u64; 16]>(), &set);
        setpriority(0, tid as u32, 19);
    }
}

#[cfg(not(target_os = "linux"))]
fn os_demote(_tid: i32, _mask: u64) {}

/// The CPU time thread `tid` of this process has used, in ms (Linux).
fn thread_cpu_ms(tid: i32) -> Option<u64> {
    if tid == 0 {
        return None;
    }
    // (user and system time in ticks of 10 ms, after the name in brackets)
    let stat = fs::read_to_string(format!("/proc/self/task/{tid}/stat")).ok()?;
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(11);
    Some((fields.next()?.parse::<u64>().ok()? + fields.next()?.parse::<u64>().ok()?) * 10)
}

/// This process's largest resident size so far, in MB (Linux).
fn peak_rss_mb() -> Option<u64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("VmHWM:"))?;
    Some(line.split_whitespace().nth(1)?.parse::<u64>().ok()? / 1024)
}

#[cfg(target_os = "linux")]
fn os_tune(tid: i32, cpu: Option<usize>, nice: i32, rt: Option<i32>, reset: bool) -> String {
    #[repr(C)]
    struct SchedParam {
        priority: i32,
    }
    extern "C" {
        fn sched_setaffinity(pid: i32, size: usize, set: *const [u64; 16]) -> i32;
        fn setpriority(which: i32, who: u32, prio: i32) -> i32;
        fn syscall(n: i64, ...) -> i64;
    }
    const PRIO_PROCESS: i32 = 0; // with a thread id: that thread alone (Linux)
    const SCHED_OTHER: i64 = 0;
    const SCHED_FIFO: i64 = 1;
    // (the system call itself: musl's sched_setscheduler is a stub that fails with ENOSYS)
    const SYS_SCHED_SETSCHEDULER: i64 = if cfg!(target_arch = "aarch64") { 119 } else { 144 };
    let err = || std::io::Error::last_os_error().to_string();
    // (0 is the calling thread for the two sched calls; setpriority wants the id)
    let own = os_tid();
    let shown = if tid == 0 { own } else { tid };
    let mut out = Vec::new();
    // SAFETY (the calls below): plain system calls on a thread of this process, with valid pointers
    if let Some(c) = cpu.filter(|&c| c < 1024) {
        let mut set = [0u64; 16]; // glibc's cpu_set_t: 1024 bits
        set[c / 64] |= 1 << (c % 64);
        let r = unsafe { sched_setaffinity(tid, std::mem::size_of::<[u64; 16]>(), &set) };
        out.push(if r == 0 { format!("pinned to CPU {c}") } else { format!("pin to CPU {c} failed: {}", err()) });
    }
    if let Some(p) = rt {
        let param = SchedParam { priority: p };
        let r = unsafe { syscall(SYS_SCHED_SETSCHEDULER, tid as i64, SCHED_FIFO, &param as *const SchedParam) };
        out.push(if r == 0 { format!("SCHED_FIFO {p}") } else { format!("SCHED_FIFO {p} failed: {}", err()) });
    } else {
        if reset {
            let param = SchedParam { priority: 0 };
            unsafe { syscall(SYS_SCHED_SETSCHEDULER, tid as i64, SCHED_OTHER, &param as *const SchedParam) };
        }
        if nice != 0 || reset {
            let r = unsafe { setpriority(PRIO_PROCESS, shown as u32, nice) };
            out.push(if r == 0 { format!("nice {nice}") } else { format!("nice {nice} failed: {}", err()) });
        }
    }
    format!("tid {shown}, {}", if out.is_empty() { "unchanged".into() } else { out.join(", ") })
}

/// (deep8) FM1_SDL_CPUS=<a,b,...>: keep this thread, and every thread SDL and the audio client
/// start from it later, on these CPUs; `auto`: every CPU but the emulator thread's and the core 1
/// worker's (FM1_EMU_CPU, FM1_CORE1_CPU). Default off: on the Brick those threads ran on CPUs 0 and
/// 1 anyway and it measured no gain (docs/changes-from-upstream.md). FM1_PIN=0 turns it off too.
fn keep_off_emulator_cpus() {
    if std::env::var("FM1_PIN").is_ok_and(|v| v == "0") {
        return;
    }
    let num = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<usize>().ok());
    let n = thread::available_parallelism().map_or(1, |n| n.get());
    let mask: u64 = match std::env::var("FM1_SDL_CPUS").ok().as_deref() {
        None | Some("all") => return,
        Some(list) if list != "auto" => list.split(',').filter_map(|c| c.trim().parse::<u32>().ok()).filter(|&c| c < 64).fold(0, |m, c| m | 1 << c),
        Some(_) => {
            let taken = [num("FM1_EMU_CPU"), num("FM1_CORE1_CPU")];
            if taken.iter().all(|c| c.is_none()) {
                return;
            }
            (0..n.min(64)).filter(|c| !taken.contains(&Some(*c))).fold(0, |m, c| m | 1 << c)
        }
    };
    if mask != 0 {
        eprintln!("Thread main (SDL and audio threads inherit it): {}", os_affinity(mask));
    }
}

#[cfg(target_os = "linux")]
fn os_affinity(mask: u64) -> String {
    extern "C" {
        fn sched_setaffinity(pid: i32, size: usize, set: *const [u64; 16]) -> i32;
    }
    let mut set = [0u64; 16];
    set[0] = mask;
    // SAFETY: a plain system call on this thread with a valid pointer
    let r = unsafe { sched_setaffinity(0, std::mem::size_of::<[u64; 16]>(), &set) };
    if r == 0 { format!("CPU mask {mask:#x}") } else { format!("CPU mask {mask:#x} failed: {}", std::io::Error::last_os_error()) }
}

#[cfg(not(target_os = "linux"))]
fn os_affinity(_mask: u64) -> String {
    "unchanged (Linux only)".into()
}

#[cfg(not(target_os = "linux"))]
fn os_tune(_tid: i32, _cpu: Option<usize>, _nice: i32, _rt: Option<i32>, _reset: bool) -> String {
    "unchanged (pinning and priority are Linux only)".into()
}

/// What the SDL thread and the emulator thread share.
#[derive(Default)]
struct Shared {
    /// either side ends the run
    stop: AtomicBool,
    /// the SDL audio device in queue mode, opened by the SDL thread (0: not yet; u32::MAX: none).
    /// (deep8) The emulator thread queues its samples on the device itself and reads the queue's
    /// size there. Before, the samples went through a channel to the SDL thread, and waited in
    /// it whenever that thread was inside a frame's present while the device ran dry.
    audio_dev: AtomicU32,
    /// times the emulator found the device's queue empty while playing, for the Display line
    drains: AtomicU64,
    /// the SDL thread wants the next LCD frame (`lcd`)
    want_frame: AtomicBool,
    /// a frame the emulator put here, its number, and the rows [from, to) that changed since the
    /// SDL thread last took it (deep8: only those are copied, converted and uploaded)
    lcd: Mutex<(u64, Vec<u16>, (usize, usize))>,
    /// a machine booted behind the picker: PHASE_BOOT, then PHASE_PARKED once ready
    phase: AtomicU32,
    /// the picker chose this machine: leave the preboot (or the park) and run in view
    go: AtomicBool,
    /// what a parked emulator thread waits on (for `go` or `stop`)
    park: (Mutex<()>, Condvar),
    /// the emulator thread's id (Linux), for `demote`
    emu_tid: AtomicI32,
    /// the run in view, for the picker's record of it: its 5 s report windows, the sum of their
    /// speeds and the first one's (hundredths of real time)
    windows: AtomicU32,
    speed_sum: AtomicU64,
    speed_first: AtomicU32,
    /// the watchdog ended the run: the firmware drew nothing and played nothing
    dead: AtomicBool,
}

const PHASE_BOOT: u32 = 0;
const PHASE_PARKED: u32 = 1;

impl Shared {
    /// After setting `go` or `stop`: wake the emulator thread if it is parked.
    fn wake(&self) {
        let _guard = self.park.0.lock();
        self.park.1.notify_all();
    }
}

enum Cmd {
    Action(Action),
    Stop,
}

const AUDIO_LEAD: u32 = 7_056; // 40 ms of 44.1 kHz stereo i16

/// The emulator thread: runs the machine ahead of the audio device, sends its samples, puts
/// LCD frames out when asked, and reports its speed.
fn emulate(
    machine: &mut Machine,
    shared: &Shared,
    commands: &mpsc::Receiver<Cmd>,
    watch: Option<BootWatch>,
    preboot: &str,
) -> Result<(), String> {
    // (the SDL thread opens the audio device right after starting this thread, or right after
    // choosing a machine that booted behind the picker: either way this is where the run in view
    // begins, with an empty audio queue, the lead at its base and the pacing clock at zero)
    let wait = Instant::now();
    while shared.audio_dev.load(Ordering::Relaxed) == 0 && wait.elapsed() < Duration::from_secs(3) && !shared.stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(1));
    }
    let dev = match shared.audio_dev.load(Ordering::Relaxed) {
        0 | u32::MAX => None,
        dev => Some(dev),
    };
    let (mut playing, mut was_empty) = (false, false);
    let mut window_drains = 0u32;
    // (deep10) where this thread's wall time goes, for the log (FM1_DIAG=0: off)
    let mut diag = diag::Diag::new(park::Slot::of_thread(), machine.core1_waits(), machine.jit_churn());
    let start = Instant::now();
    let mut first_step = true;
    let mut frame_no = 0u64;
    let mut last_rev: Option<u32> = None;
    let mut report_start = start;
    // (a machine that booted behind the picker starts here with guest time and counts behind it)
    let start_ms = machine.soc.periph.ms();
    let mut report_guest_ms = start_ms;
    let mut report_guest_misses = machine.soc.refill.starved;
    let mut report_quiet_misses = machine.soc.refill.starved_quiet;
    // (M2d) the true misses: halves the DMA played again word for word, or cleared between two
    // sounding ones (fm1-soc refill.rs); `starved` (the level-pattern rules) stays as a diagnosis
    let mut report_true_misses = (machine.soc.refill.replayed, machine.soc.refill.dropped);
    // (M2c) the sound this window produced: level, peak and note onsets (a 1 ms envelope rising
    // 12 dB over the 3 ms before it, above -60 dBFS, 20 ms apart: harness/e2-check.py's rule),
    // so that a window with no missed refills can be told from one with no sound
    let mut alevel = AudioLevel::default();
    let mut report_insns = (machine.cpu.insn_count, machine.cpu1.as_ref().map_or(0, |c| c.insn_count), machine.soc.periph.skipped);
    machine.soc.periph.audio.clear();
    let mut emulation_time = Duration::ZERO;
    // (testing: FM1_UNPACED=1 runs the machine as fast as it goes, ahead of the audio device,
    // whose queue drops what is too far ahead: the reported speed is then the port's capacity)
    let unpaced = std::env::var_os("FM1_UNPACED").is_some_and(|v| v != "0");
    // FM1_AUDIO_LEAD_MS: how far ahead of the device the emulator keeps the audio (default 40)
    let audio_lead = std::env::var("FM1_AUDIO_LEAD_MS").ok().and_then(|v| v.parse::<u32>().ok()).filter(|&ms| (10..=500).contains(&ms)).map_or(AUDIO_LEAD, |ms| ms * 4 * 441 / 10);
    // (deep8) FM1_AUDIO_LEAD_MAX_MS (default 80): each time the device's queue runs empty the lead
    // grows by 5 ms, up to this; after 5 s without that it shrinks by 5 ms, down to
    // FM1_AUDIO_LEAD_MS. The device takes 1024 frames (23 ms) at a time, so a 40 ms lead leaves
    // 17 ms: a burst of guest work at a note's start emptied the queue although the emulator had
    // time to spare (SHRUB, played notes: 0.98x at 96% busy; with 60 ms 1.00x). A value at or
    // below FM1_AUDIO_LEAD_MS keeps the lead fixed.
    let lead_max = std::env::var("FM1_AUDIO_LEAD_MAX_MS").ok().and_then(|v| v.parse::<u32>().ok()).filter(|&ms| ms <= 500).map_or(2 * AUDIO_LEAD, |ms| ms * 4 * 441 / 10).max(audio_lead);
    let lead_base = audio_lead;
    let mut audio_lead = audio_lead;
    // FM1_BOOT_AHEAD (deep6): a firmware's boot runs unpaced with its audio muted (the LCD still
    // shown, input still taken) until the emulator has kept ahead of real time for two guest seconds
    // in a row (each took at most 0.95 s of the emulator thread), or guest 40 s. Then paced audio
    // starts. `1`: on; `0` (default): off. Off by default: with notes played from the start, a
    // firmware that never got ahead of real time (Brick 0.57x) stayed muted to the 40 s cap.
    // A firmware chosen in the picker before its boot behind it was ready goes on the same way
    // (`watch`, with the preboot's own limits: section 13).
    let mut ahead = watch.or_else(|| {
        match std::env::var("FM1_BOOT_AHEAD").as_deref() {
            Ok("1") => true,
            _ => false,
        }
        .then(|| BootWatch::new(machine, 2000, 40_000, false))
    });
    let mut boot_ahead = ahead.is_some();
    // (deep6) every switch that changes how this firmware runs, as it took effect
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| "-".into());
    eprintln!(
        "Switches: guest clock {} MHz, boot ahead {}, threaded core 1 {}, core 1 rearm {}, audio lead {}-{} ms, audio queued by the emulator thread, audio samples {}, wait idle {} (FM1_WAIT_IDLE={}), preboot {} (FM1_PREBOOT={}; this firmware {preboot})",
        machine.soc.periph.hz / 1_000_000 / machine.soc.periph.cycle_ticks.max(1),
        boot_ahead, env("FM1_THREADED_CORE1"),
        env("FM1_CORE1_REARM"), lead_base * 10 / (4 * 441), lead_max * 10 / (4 * 441), env("FM1_AUDIO_SAMPLES"),
        machine.soc.loop_skip.free, env("FM1_WAIT_IDLE"),
        match std::env::var("FM1_PREBOOT").as_deref() { Ok("0") => "off", Ok("seq") => "one after the other", _ => "two at once" }, env("FM1_PREBOOT"),
    );
    if boot_ahead {
        eprintln!("Boot ahead: running unpaced, audio muted");
    }
    // (testing: FM1_PMU=<hex,...> counts these raw PMU events on this thread, Linux)
    let pmu = pmu::Counters::open();
    let mut pmu_last = pmu.read();
    // (testing: FM1_LCD_FULL=1 hands over every row of every frame, as before deep8;
    // FM1_LCD_TEST=present hands over nothing while the SDL thread still draws)
    let lcd_full = std::env::var_os("FM1_LCD_FULL").is_some_and(|v| v != "0");
    let lcd_none = std::env::var("FM1_LCD_TEST").is_ok_and(|v| v == "present");
    while !shared.stop.load(Ordering::Relaxed) {
        while let Ok(cmd) = commands.try_recv() {
            match cmd {
                Cmd::Action(action) => {
                    diag.inputs += 1;
                    machine.soc.periph.apply(&action)
                }
                Cmd::Stop => return Ok(()),
            }
        }
        diag.mark(diag::INPUT);
        // SAFETY (here and below): SDL's queue calls may be made from any thread; `dev` stays open
        // until this thread has ended
        let queued = dev.map_or(u32::MAX, |dev| unsafe { sdl2::sys::SDL_GetQueuedAudioSize(dev) });
        if let Some(dev) = dev {
            if !playing && queued >= audio_lead {
                unsafe { sdl2::sys::SDL_PauseAudioDevice(dev, 0) };
                eprintln!("Audio playback started");
                playing = true;
            }
            let empty = playing && queued == 0;
            if empty && !was_empty {
                shared.drains.fetch_add(1, Ordering::Relaxed);
                window_drains += 1;
                audio_lead = (audio_lead + 882).min(lead_max);
            }
            was_empty = empty;
        }
        diag.mark(diag::SIZE);
        diag.queue(queued, playing);
        let needs_run = if unpaced || boot_ahead {
            true
        } else if queued != u32::MAX && machine.soc.periph.audio_halves > 0 {
            queued < audio_lead
        } else {
            machine.soc.periph.ms() - start_ms < start.elapsed().as_millis() as u64 + 25
        };
        if needs_run {
            if first_step {
                eprintln!("Entering emulator execution");
            }
            let (insns, before_ms) = (machine.cpu.insn_count, machine.soc.periph.ms());
            diag.mark(diag::OTHER);
            run_step(machine)?;
            let took = Duration::from_nanos(diag.mark(diag::RUN));
            emulation_time += took;
            if let Some(w) = ahead.as_mut() {
                if w.step(took, machine) {
                    let now_ms = machine.soc.periph.ms();
                    ahead = None;
                    boot_ahead = false;
                    machine.soc.periph.audio.clear();
                    eprintln!("Boot ahead: done at guest {now_ms} ms, {:.1} s after start; paced audio from here", start.elapsed().as_secs_f64());
                }
            }
            if first_step {
                eprintln!("First emulator step completed");
                first_step = false;
            }
            let samples = &mut machine.soc.periph.audio;
            if let Some(dev) = dev.filter(|_| !samples.is_empty() && !boot_ahead && !(unpaced && queued >= 4 * AUDIO_LEAD)) {
                unsafe { sdl2::sys::SDL_QueueAudio(dev, samples.as_ptr().cast(), samples.len() as u32 * 2) };
                usbaudio::push(samples);
            }
            alevel.add(samples);
            // (the buffer is kept: its allocation is reused by the next run)
            samples.clear();
            diag.mark(diag::QUEUE);
            diag.pass_end(took.as_nanos() as u64, machine.cpu.insn_count - insns, (before_ms, machine.soc.periph.ms()), machine.core1_waits(), machine.jit_churn());
        } else {
            thread::sleep(Duration::from_micros(500));
            diag.slept(500_000);
        }
        if shared.want_frame.load(Ordering::Relaxed) && last_rev != Some(machine.soc.lcd.revision) {
            last_rev = Some(machine.soc.lcd.revision);
            frame_no += 1;
            // (deep8) the rows the firmware changed since the last frame taken: copying all 115 KB
            // 30 times a second went through this thread's caches (section 12)
            let l = &mut machine.soc.lcd;
            let (lo, hi) = if lcd_full { (0, LCD as usize) } else { (l.dirty_lo as usize, (l.dirty_hi as usize).min(LCD as usize)) };
            (l.dirty_lo, l.dirty_hi) = (u16::MAX, 0);
            let w = LCD as usize;
            if lcd_none {
            } else if let Ok(mut lcd) = shared.lcd.lock() {
                lcd.0 = frame_no;
                if lcd.1.len() != l.fb.len() {
                    lcd.1.clone_from(&l.fb);
                    lcd.2 = (0, w);
                } else if lo < hi {
                    lcd.1[lo * w..hi * w].copy_from_slice(&l.fb[lo * w..hi * w]);
                    lcd.2 = (lcd.2 .0.min(lo), lcd.2 .1.max(hi));
                }
            }
            shared.want_frame.store(false, Ordering::Relaxed);
            diag.mark(diag::LCD);
        }
        let elapsed = report_start.elapsed();
        if elapsed >= Duration::from_secs(5) {
            let guest_ms = machine.soc.periph.ms();
            let guest_misses = machine.soc.refill.starved;
            let quiet_misses = machine.soc.refill.starved_quiet;
            let true_misses = (machine.soc.refill.replayed, machine.soc.refill.dropped);
            let seconds = elapsed.as_secs_f64();
            let insns = (
                machine.cpu.insn_count,
                machine.cpu1.as_ref().map_or(0, |c| c.insn_count),
                machine.soc.periph.skipped,
            );
            let guest_s = (guest_ms - report_guest_ms).max(1) as f64 / 1000.0;
            eprintln!(
                "Guest load: core 0 {:.0} M insns/s, core 1 {:.0} M insns/s, skipped {:.0} M cycles/s (per guest second)",
                (insns.0 - report_insns.0) as f64 / guest_s / 1e6,
                (insns.1 - report_insns.1) as f64 / guest_s / 1e6,
                (insns.2 - report_insns.2) as f64 / guest_s / 1e6,
            );
            report_insns = insns;
            let now = pmu.read();
            if !now.is_empty() {
                let d: Vec<String> = now.iter().zip(&pmu_last).map(|(a, b)| format!("{:.3}", (a - b) as f64 / guest_s / 1e9)).collect();
                eprintln!("PMU per guest second (G): {}", d.join(" "));
            }
            pmu_last = now;
            eng::report(guest_s);
            eprintln!(
                "Performance: {:.2}x real time, CPU emulation {:.0}% (own thread), {} missed guest refills (replayed {}, dropped {}; old rules {}, {} in quiet tails), audio lead {} ms",
                (guest_ms - report_guest_ms) as f64 / (1000.0 * seconds),
                emulation_time.as_secs_f64() / seconds * 100.0,
                (true_misses.0 + true_misses.1).saturating_sub(report_true_misses.0 + report_true_misses.1),
                true_misses.0.saturating_sub(report_true_misses.0),
                true_misses.1.saturating_sub(report_true_misses.1),
                guest_misses.saturating_sub(report_guest_misses),
                quiet_misses.saturating_sub(report_quiet_misses),
                audio_lead * 10 / (4 * 441),
            );
            report_quiet_misses = quiet_misses;
            report_true_misses = true_misses;
            eprintln!("{}", alevel.line());
            alevel.reset();
            // (and, in `report`, for the picker: how the firmware ran in this window, and the
            // watchdog, worked out there from what is handed over as it is)
            diag.report(machine.core1_waits(), machine.jit_churn(), audio_lead, shared, guest_ms - report_guest_ms, seconds, machine.soc.lcd.revision, machine.soc.periph.audio_halves);
            if std::mem::take(&mut window_drains) == 0 {
                audio_lead = audio_lead.saturating_sub(882).max(lead_base);
            }
            report_start = Instant::now();
            report_guest_ms = guest_ms;
            report_guest_misses = guest_misses;
            emulation_time = Duration::ZERO;
        }
    }
    Ok(())
}

/// The FM-1's panel as the emulator numbers it (fm1-map): 14 buttons with matrix ids 0..13, then
/// the 27 keys F3..G5 from id 14, and seven encoders.
/// A button's name as `BUTTONS` has it: SCL (this port's name for SEL before) is SEL.
fn button_name(name: &str) -> &str {
    if name == "SCL" { "SEL" } else { name }
}

/// (the button between FX and ENV is SEL, as printed on the FM-1; layouts written with its old
/// name here, SCL, still read: `button_name`)
const BUTTONS: [&str; 14] = ["OCT-", "OCT+", "FX", "SEL", "ENV", "LFO", "EDIT", "GLO", "HOME", "SAVE", "ARP", "SEQ", "PLAY", "REC"];
const REC: u8 = 13;
const KEY0: u8 = 14;
const NKEYS: u8 = 27;
const ENC_SELECT: u8 = 0;
const ENC_PRESETS: u8 = 6;
/// The knobs a focus can be on (R2 + Y X B A, `focus`): (name, encoder id; none: the MASTER pot,
/// ADC channel 4).
const KNOBS: [(&str, Option<u8>); 6] = [("ALGORITHM", Some(1)), ("KNOB1", Some(2)), ("KNOB2", Some(3)), ("KNOB3", Some(4)), ("KNOB4", Some(5)), ("MASTER", None)];
const POT_ADC: u8 = 4;
/// What Y, B, A and X play, in semitones above the root key (left to right, X on top the highest).
const SHAPES: [(&str, [u8; 4]); 4] = [("MAJOR", [0, 4, 7, 12]), ("MINOR", [0, 3, 7, 12]), ("FIFTHS", [0, 7, 12, 19]), ("ROW", [0, 1, 2, 3])];
/// (u1) A modifier held this long with nothing pressed shows the big overlay; L2 let go sooner,
/// with nothing pressed, lets every latch go.
const MODIFIER_IDLE: Duration = Duration::from_millis(400);

fn key_name(key: u8) -> String {
    let midi = 53 + key as usize;
    format!("{}{}", ["C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B"][midi % 12], midi / 12 - 1)
}

/// (u1) What the buttons are, by what is held: PLAY (nothing; or NAVIGATE, the slider or the port
/// menu's mode), FUNCTION (L2: the FM-1's 14 buttons), KNOBS (R2: the encoders), KEYS (both).
#[derive(Clone, Copy, PartialEq, Debug)]
enum Layer {
    Play,
    Function,
    Knobs,
    Keys,
    Navigate,
}

const LAYERS: [Layer; 5] = [Layer::Play, Layer::Function, Layer::Knobs, Layer::Keys, Layer::Navigate];
/// the layers' sections in a `.controls` file, and their titles on screen
const LAYER_KEYS: [&str; 5] = ["play", "function", "knobs", "keys", "navigate"];
const LAYER_TITLES: [&str; 5] = ["PLAY", "FUNCTION L2", "KNOBS R2", "KEYS L2+R2", "NAVIGATE"];
const LAYER_NAMES: [&str; 5] = ["PLAY", "FUNCTION", "KNOBS", "KEYS", "NAVIGATE"];

/// (u1) What a layer gives a control to: the Brick's buttons (L2 and R2 choose the layer, MENU is
/// the port menu) and the Pro's four stick axes, as a `.controls` file names them.
const NSLOTS: usize = 20;
const SLOT_PADS: [Option<Pad>; NSLOTS] = [
    Some(Pad::Up),
    Some(Pad::Down),
    Some(Pad::Left),
    Some(Pad::Right),
    Some(Pad::A),
    Some(Pad::B),
    Some(Pad::X),
    Some(Pad::Y),
    Some(Pad::L1),
    Some(Pad::R1),
    Some(Pad::Start),
    Some(Pad::Select),
    Some(Pad::L3),
    Some(Pad::R3),
    Some(Pad::F1),
    Some(Pad::F2),
    None,
    None,
    None,
    None,
];
const SLOT_KEYS: [&str; NSLOTS] = ["up", "down", "left", "right", "A", "B", "X", "Y", "L1", "R1", "start", "select", "L3", "R3", "F1", "F2", "stick-l-v", "stick-l-h", "stick-r-v", "stick-r-h"];
const SLOT_SHORT: [&str; NSLOTS] = ["^", "v", "<", ">", "A", "B", "X", "Y", "L1", "R1", "ST", "SE", "L3", "R3", "F1", "F2", "LV", "LH", "RV", "RH"];
/// the first stick axis's slot (left v, left h, right v, right h)
const STICK0: usize = 16;
/// The encoders by id, as controls are named.
const ENC_NAMES: [&str; 7] = ["SELECT", "ALGORITHM", "KNOB1", "KNOB2", "KNOB3", "KNOB4", "PRESETS"];
const ENC_SHORT: [&str; 7] = ["SEL", "ALGO", "K1", "K2", "K3", "K4", "PRES"];

fn slot_of(pad: Pad) -> Option<usize> {
    SLOT_PADS.iter().position(|p| *p == Some(pad))
}

/// (u1) A slot shown on this device: the sticks' and L3/R3 on a Pro, F1/F2 where they were found.
fn slot_shown(slot: usize) -> bool {
    match slot {
        12 | 13 | STICK0.. => PRO.load(Ordering::Relaxed),
        14 | 15 => evin::KEYS.load(Ordering::Relaxed),
        _ => true,
    }
}

/// (p5) What a Brick button does in a layer: an FM-1 control, or something of the port's own.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Bind {
    None,
    /// one of the 14 buttons (matrix id), held while the Brick button is
    Button(u8),
    /// a panel key (0 = F3 .. 26 = G5), held
    Key(u8),
    /// one of the four notes (root, third, fifth, octave in MAJOR), held
    Note(u8),
    /// an encoder turned a click (+1 / -1); repeats while held (on a stick: its direction)
    Enc(u8, i8),
    /// the MASTER pot moved a step
    Master(i8),
    /// (u1) the knob `Turn` turns: `KNOBS[n]`
    Focus(u8),
    /// the focus moved to the knob before or after
    Knob(i8),
    /// the focused knob turned
    Turn(i8),
    /// the four notes' root key moved (1: a semitone, 12: an octave)
    Root(i8),
    /// the four notes' shape changed
    Shape(i8),
    /// (u1) the port menu (MENU)
    Menu,
    /// (u1) back to the firmwares (F1), the save written first
    Back,
    /// (u1) the function buttons held are latched; with none held, every latch is let go (F2)
    Latch,
    /// every latch let go
    Unlatch,
    /// (u1) PLAY and NAVIGATE swapped
    Mode,
}

impl Bind {
    /// As a `.controls` file and the editor write it.
    fn name(self) -> String {
        let sign = |d: i8| if d < 0 { "-" } else { "+" };
        match self {
            Bind::None => "none".into(),
            Bind::Button(id) => BUTTONS[id as usize].into(),
            Bind::Key(k) => format!("key {}", key_name(k)),
            Bind::Note(i) => format!("note{}", i + 1),
            Bind::Enc(e, d) => format!("{}{}", ENC_NAMES[e as usize], sign(d)),
            Bind::Master(d) => format!("MASTER{}", sign(d)),
            Bind::Focus(k) => format!("focus {}", KNOBS[k as usize % 6].0),
            Bind::Knob(d) => if d < 0 { "knob-prev" } else { "knob-next" }.into(),
            Bind::Turn(d) => if d < 0 { "knob-down" } else { "knob-up" }.into(),
            Bind::Root(d) => match d {
                -1 => "root-down",
                1 => "root-up",
                d if d < 0 => "root-octave-down",
                _ => "root-octave-up",
            }
            .into(),
            Bind::Shape(d) => if d < 0 { "shape-prev" } else { "shape-next" }.into(),
            Bind::Menu => "menu".into(),
            Bind::Back => "firmwares".into(),
            Bind::Latch => "latch-held".into(),
            Bind::Unlatch => "unlatch-all".into(),
            Bind::Mode => "play-navigate".into(),
        }
    }

    /// Short, for the editor's columns and the overlay (at most 8 letters).
    fn short(self) -> String {
        let sign = |d: i8| if d < 0 { "-" } else { "+" };
        match self {
            Bind::None => "-".into(),
            Bind::Button(id) => BUTTONS[id as usize].into(),
            Bind::Key(k) => key_name(k),
            Bind::Note(i) => format!("note{}", i + 1),
            Bind::Enc(e, d) => format!("{}{}", ENC_SHORT[e as usize], sign(d)),
            Bind::Master(d) => format!("MAST{}", sign(d)),
            Bind::Focus(k) => ["ALGO", "KNOB1", "KNOB2", "KNOB3", "KNOB4", "MASTER"][k as usize % 6].into(),
            Bind::Knob(d) => if d < 0 { "knob<" } else { "knob>" }.into(),
            Bind::Turn(d) => format!("turn{}", sign(d)),
            Bind::Root(d) if d.abs() == 1 => format!("root{}", sign(d)),
            Bind::Root(d) => format!("oct{}", sign(d)),
            Bind::Shape(d) => format!("shape{}", sign(d)),
            Bind::Menu => "menu".into(),
            Bind::Back => "back".into(),
            Bind::Latch => "latch".into(),
            Bind::Unlatch => "unlatch".into(),
            Bind::Mode => "mode".into(),
        }
    }

    /// Err(true): a control of the old L2 cursor (left out, with a word in the log); Err(false):
    /// not a control.
    fn parse(text: &str) -> Result<Bind, bool> {
        let t = text.trim();
        let up = t.to_uppercase();
        if let Some(k) = up.strip_prefix("KEY ") {
            return parse_key(k).map(Bind::Key).ok_or(false);
        }
        if let Some(k) = up.strip_prefix("FOCUS ") {
            return KNOBS.iter().position(|(n, _)| *n == k.trim()).map(|k| Bind::Focus(k as u8)).ok_or(false);
        }
        if let Some(id) = BUTTONS.iter().position(|b| *b == button_name(&up)) {
            return Ok(Bind::Button(id as u8));
        }
        if let Some(n) = up.strip_prefix("NOTE").and_then(|n| n.parse::<u8>().ok()).filter(|n| (1..=4).contains(n)) {
            return Ok(Bind::Note(n - 1));
        }
        let (base, d) = match up.strip_suffix('+') {
            Some(b) => (b, 1),
            None => (up.strip_suffix('-').unwrap_or(""), -1),
        };
        if let Some(e) = ENC_NAMES.iter().position(|n| *n == base) {
            return Ok(Bind::Enc(e as u8, d));
        }
        if base == "MASTER" {
            return Ok(Bind::Master(d));
        }
        Ok(match t.to_lowercase().as_str() {
            "none" => Bind::None,
            "knob-prev" => Bind::Knob(-1),
            "knob-next" => Bind::Knob(1),
            "knob-down" => Bind::Turn(-1),
            "knob-up" => Bind::Turn(1),
            "root-down" => Bind::Root(-1),
            "root-up" => Bind::Root(1),
            "root-octave-down" => Bind::Root(-12),
            "root-octave-up" => Bind::Root(12),
            "shape-prev" => Bind::Shape(-1),
            "shape-next" => Bind::Shape(1),
            "menu" | "help" => Bind::Menu,
            "firmwares" | "back" => Bind::Back,
            "latch-held" => Bind::Latch,
            "unlatch-all" => Bind::Unlatch,
            "play-navigate" => Bind::Mode,
            "cursor-up" | "cursor-down" | "cursor-left" | "cursor-right" | "press-cursor" | "latch" => return Err(true),
            _ => return Err(false),
        })
    }

    /// Turns or moves something: repeats while its button is held.
    fn repeats(self) -> bool {
        matches!(self, Bind::Enc(..) | Bind::Master(_) | Bind::Knob(_) | Bind::Turn(_) | Bind::Root(_) | Bind::Shape(_))
    }

    /// (u1) What a stick axis can do: turn something.
    fn for_stick(self) -> bool {
        matches!(self, Bind::None | Bind::Enc(..) | Bind::Master(_) | Bind::Turn(_))
    }

    /// The control a label (`[labels]`) is for.
    fn control(self) -> Option<&'static str> {
        match self {
            Bind::Button(id) => Some(BUTTONS[id as usize]),
            Bind::Enc(e, _) => Some(ENC_NAMES[e as usize]),
            Bind::Master(_) => Some("MASTER"),
            Bind::Focus(k) => Some(KNOBS[k as usize % 6].0),
            _ => None,
        }
    }

    /// Its colour on screen: function buttons green (REC red), notes amber, encoders blue.
    fn color(self) -> gfx::Rgb {
        match self {
            Bind::Button(REC) => gfx::RED,
            Bind::Button(_) => gfx::GREEN,
            Bind::Note(_) | Bind::Key(_) => gfx::AMBER,
            Bind::Enc(..) | Bind::Master(_) | Bind::Focus(_) | Bind::Knob(_) | Bind::Turn(_) => gfx::BLUE,
            _ => gfx::FG,
        }
    }
}

/// A key's name (F3, C#4, ...) to its number on the panel (0 = F3).
fn parse_key(name: &str) -> Option<u8> {
    let up = name.trim().to_uppercase();
    (0..NKEYS).find(|&k| key_name(k).to_uppercase() == up)
}

/// (p5) Every control the editor offers, in groups (left / right jump between them); (u1) a stick
/// axis only turns things.
fn bind_choices(stick: bool) -> Vec<(u8, Bind)> {
    let mut v: Vec<(u8, Bind)> = vec![(0, Bind::None)];
    if !stick {
        v.extend((0..14).map(|id| (1, Bind::Button(id))));
        v.extend((0..4).map(|i| (2, Bind::Note(i))));
    }
    for e in [ENC_PRESETS, ENC_SELECT, 1, 2, 3, 4, 5] {
        v.extend([(3, Bind::Enc(e, 1)), (3, Bind::Enc(e, -1))]);
    }
    v.extend([(3, Bind::Master(1)), (3, Bind::Master(-1))]);
    v.extend([(4, Bind::Turn(1)), (4, Bind::Turn(-1))]);
    if !stick {
        v.extend((0..6).map(|k| (4, Bind::Focus(k))));
        v.extend([(4, Bind::Knob(-1)), (4, Bind::Knob(1))]);
        v.extend([(5, Bind::Menu), (5, Bind::Back), (5, Bind::Latch), (5, Bind::Unlatch), (5, Bind::Mode)]);
        v.extend([(6, Bind::Root(-1)), (6, Bind::Root(1)), (6, Bind::Root(-12)), (6, Bind::Root(12)), (6, Bind::Shape(-1)), (6, Bind::Shape(1))]);
        v.extend((0..NKEYS).map(|k| (7, Bind::Key(k))));
    }
    v
}

/// (p5) The button layout of one firmware: the default (the layers below), and what its
/// `fm1/saves/<sha>.controls` changes of it.
#[derive(Clone, PartialEq)]
struct Profile {
    /// per layer (`LAYERS`), per slot (`SLOT_KEYS`)
    map: [[Bind; NSLOTS]; 5],
    /// (control, text): shown beside the control's name ("KNOB1 = Cutoff")
    labels: Vec<(String, String)>,
    /// PRESETS held: a click every this many ms
    presets_ms: u64,
    /// the four notes when the firmware starts
    root: u8,
    shape: usize,
    /// (u1) R2 latches the function buttons held (`latch = auto|off`)
    latch: bool,
    /// (u1) the sticks' dead zone in % (`stick_deadzone`)
    deadzone: u8,
}

impl Profile {
    fn default_map() -> [[Bind; NSLOTS]; 5] {
        use Bind::*;
        let n = [Note(0), Note(1), Note(2), Note(3)];
        let (scl, seq, home) = (Button(3), Button(11), Button(8));
        let k = [Enc(2, 1), Enc(3, 1), Enc(4, 1), Enc(5, 1)];
        // (order: up down left right A B X Y L1 R1 start select L3 R3 F1 F2, the sticks' axes:
        // left v, left h, right v, right h; Y B A X are notes 1-4)
        let play = [Enc(ENC_PRESETS, 1), Enc(ENC_PRESETS, -1), Enc(ENC_SELECT, -1), Enc(ENC_SELECT, 1), n[2], n[1], n[3], n[0], Button(0), Button(1), Button(12), home, scl, seq, Back, Latch, k[0], k[1], k[2], k[3]];
        let function = [Button(7), Button(3), Enc(1, -1), Enc(1, 1), Button(5), Button(2), Button(4), Button(6), Button(10), Button(11), Button(REC), Button(9), scl, seq, Back, Latch, k[0], k[1], k[2], k[3]];
        let knobs = [Turn(1), Turn(-1), Enc(1, -1), Enc(1, 1), Focus(4), Focus(3), Focus(2), Focus(1), Master(-1), Master(1), Button(12), home, scl, seq, Back, Latch, Enc(ENC_PRESETS, 1), Master(1), Enc(1, 1), Enc(ENC_SELECT, 1)];
        let keys = [Shape(-1), Shape(1), Root(-1), Root(1), n[2], n[1], n[3], n[0], Root(-12), Root(12), Menu, home, scl, seq, Back, Latch, k[0], k[1], k[2], k[3]];
        // (NAVIGATE: Baud Girl's menus as its manual has them: SELECT moves, ALGORITHM changes,
        // SEL enters, HOME goes back)
        let navigate = [Enc(ENC_PRESETS, 1), Enc(ENC_PRESETS, -1), Enc(ENC_SELECT, -1), Enc(ENC_SELECT, 1), scl, home, Button(6), Button(9), Button(0), Button(1), Button(12), home, scl, seq, Back, Latch, k[0], k[1], k[2], k[3]];
        [play, function, knobs, keys, navigate]
    }

    fn default() -> Profile {
        Profile { map: Profile::default_map(), labels: Vec::new(), presets_ms: 120, root: 7, shape: 0, latch: true, deadzone: 25 }
    }

    fn label(&self, control: &str) -> Option<&str> {
        self.labels.iter().find(|(c, _)| c == control).map(|(_, t)| t.as_str())
    }

    /// A `.controls` file: what is not understood is said in the log and left out. (u1) The old
    /// `[panel]` is read as `[function]`; its cursor controls are left out with a word in the log.
    fn parse(text: &str) -> Profile {
        let mut p = Profile::default();
        let mut section = String::new();
        for (n, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                section = name.trim().to_lowercase();
                if section == "panel" {
                    eprintln!("Controls file, line {}: [panel] (the old L2 layer) is read as [function]", n + 1);
                    section = "function".into();
                }
                continue;
            }
            let bad = |why: &str| eprintln!("Controls file, line {}: {why}: {line}", n + 1);
            // (a comment after the value)
            let line = line.split(';').next().unwrap_or("").trim();
            let Some((key, value)) = line.split_once('=') else {
                bad("no `=`");
                continue;
            };
            let (key, value) = (key.trim(), value.trim());
            if let Some(layer) = LAYER_KEYS.iter().position(|k| *k == section) {
                let Some(slot) = SLOT_KEYS.iter().position(|b| b.eq_ignore_ascii_case(key)) else {
                    bad("not a Brick button (up down left right A B X Y L1 R1 start select L3 R3 F1 F2 stick-l-v stick-l-h stick-r-v stick-r-h)");
                    continue;
                };
                match Bind::parse(value) {
                    Ok(_) if LAYERS[layer] == Layer::Keys && slot == 10 => bad("L2+R2+START is always the port menu"),
                    Ok(b) if slot >= STICK0 && !b.for_stick() => bad("a stick turns an encoder, MASTER or the focused knob only"),
                    Ok(b) => p.map[layer][slot] = b,
                    Err(true) => bad("an old L2-cursor control, ignored (L2 + a button is the FM-1 button itself now)"),
                    Err(false) => bad("not a control"),
                }
                continue;
            }
            match section.as_str() {
                "labels" => {
                    let control = button_name(&key.to_uppercase()).to_string();
                    if BUTTONS.contains(&control.as_str()) || ENC_NAMES.contains(&control.as_str()) || control == "MASTER" {
                        p.labels.retain(|(c, _)| *c != control);
                        if !value.is_empty() {
                            p.labels.push((control, value.chars().take(24).collect()));
                        }
                    } else {
                        bad("not a control with a name on the panel");
                    }
                }
                "settings" => match key.to_lowercase().as_str() {
                    "presets_repeat_ms" => match value.parse::<u64>() {
                        Ok(ms) if (40..=1000).contains(&ms) => p.presets_ms = ms,
                        _ => bad("40 to 1000 ms"),
                    },
                    "root" => match parse_key(value) {
                        Some(k) => p.root = k,
                        None => bad("a key from F3 to G5"),
                    },
                    "shape" => match SHAPES.iter().position(|(n, _)| n.eq_ignore_ascii_case(value)) {
                        Some(i) => p.shape = i,
                        None => bad("MAJOR, MINOR, FIFTHS or ROW"),
                    },
                    "latch" => match value.to_lowercase().as_str() {
                        "auto" => p.latch = true,
                        "off" => p.latch = false,
                        _ => bad("auto or off"),
                    },
                    "stick_deadzone" => match value.parse::<u8>() {
                        Ok(d) if (5..=80).contains(&d) => p.deadzone = d,
                        _ => bad("5 to 80 (%)"),
                    },
                    _ => bad("unknown setting"),
                },
                _ => bad("outside [play] [function] [knobs] [keys] [navigate] [labels] [settings]"),
            }
        }
        p
    }

    /// The file: only what differs from the default.
    fn to_text(&self, firmware: &str) -> String {
        let mut t = format!(
            "# FM-1 port: the Brick's buttons for {firmware}. Only what differs from the default\n\
             # layout (port/CONTROLS.md). [play] nothing held, [function] L2, [knobs] R2, [keys] L2+R2,\n\
             # [navigate] the slider's other position: <button> = <control>, buttons up down left right\n\
             # A B X Y L1 R1 start select L3 R3 F1 F2 stick-l-v stick-l-h stick-r-v stick-r-h.\n\
             # Written by the port's editor (MENU, Customize buttons), which keeps no comments.\n"
        );
        let def = Profile::default();
        for (layer, key) in LAYER_KEYS.iter().enumerate() {
            let changed: Vec<String> = (0..NSLOTS).filter(|&i| self.map[layer][i] != def.map[layer][i]).map(|i| format!("{} = {}\n", SLOT_KEYS[i], self.map[layer][i].name())).collect();
            if !changed.is_empty() {
                t += &format!("\n[{key}]\n{}", changed.concat());
            }
        }
        if !self.labels.is_empty() {
            t += "\n[labels]\n";
            for (c, l) in &self.labels {
                t += &format!("{c} = {l}\n");
            }
        }
        let mut settings = String::new();
        if self.presets_ms != def.presets_ms {
            settings += &format!("presets_repeat_ms = {}\n", self.presets_ms);
        }
        if self.root != def.root {
            settings += &format!("root = {}\n", key_name(self.root));
        }
        if self.shape != def.shape {
            settings += &format!("shape = {}\n", SHAPES[self.shape].0);
        }
        if self.latch != def.latch {
            settings += "latch = off\n";
        }
        if self.deadzone != def.deadzone {
            settings += &format!("stick_deadzone = {}\n", self.deadzone);
        }
        if !settings.is_empty() {
            t += &format!("\n[settings]\n{settings}");
        }
        t
    }
}

/// (p5) Where a firmware's layout is kept, and the firmware's name for the screen.
struct ProfileFile {
    path: Option<PathBuf>,
    firmware: String,
}

impl ProfileFile {
    fn load(&self) -> Profile {
        match self.path.as_ref().map(fs::read_to_string) {
            Some(Ok(text)) => {
                let p = Profile::parse(&text);
                eprintln!("Controls: {} ({})", self.path.as_ref().map_or(String::new(), |p| p.display().to_string()), if p == Profile::default() { "as the default" } else { "this firmware's own layout" });
                p
            }
            _ => Profile::default(),
        }
    }

    /// Written at once (the default: the file removed).
    fn save(&self, p: &Profile) -> Result<(), String> {
        let Some(path) = &self.path else { return Ok(()) };
        if *p == Profile::default() {
            return match fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
                _ => Ok(()),
            };
        }
        let temp = path.with_extension("controls-tmp");
        fs::write(&temp, p.to_text(&self.firmware)).and_then(|_| fs::rename(&temp, path)).map_err(|e| e.to_string())?;
        eprintln!("Controls: written {}", path.display());
        Ok(())
    }
}

/// (p5) The editor (port menu, Customize buttons): its menu, waiting for a Brick button, the
/// list of controls.
#[derive(Clone, Copy, PartialEq)]
enum Edit {
    Menu(usize),
    /// "press the button to change"
    Capture,
    /// the controls for that layer's slot: the selected one and the first shown
    Choose { layer: usize, slot: usize, sel: usize, top: usize },
    ConfirmReset,
}

const EDIT_ROWS: [&str; 8] = ["Change a button", "Nothing held means", "PRESETS repeat", "R2 latches held buttons", "Stick dead zone", "Four notes start at", "Reset to default", "Done"];
const CHOOSE_ROWS: usize = 22;

/// (u1) What is over the screen while a firmware runs.
#[derive(Clone, Copy, PartialEq)]
enum Screen {
    Live,
    /// the port menu (MENU), its selected row
    Menu(usize),
    /// what the buttons do, a layer a page
    Help(usize),
    Edit(Edit),
}

const MENU_ROWS: usize = 7;

/// (u1) A stick as a rate encoder: the axis that left the dead zone first owns the gesture until
/// the stick is back in the middle; clicks are counted up at a rate that grows with deflection.
#[derive(Clone, Copy, Default)]
struct Stick {
    /// 0 vertical, 1 horizontal
    owner: Option<usize>,
    acc: f32,
}

/// The controller as the FM-1's panel while a firmware runs (u1: port/CONTROLS.md, UI-DESIGN.md).
///
/// PLAY (nothing held): the D-pad turns PRESETS (up/down) and SELECT (left/right); Y B A X play
/// four keys; L1/R1 are OCT-/OCT+; START is PLAY, SELECT is HOME.
/// FUNCTION (L2 held): every Brick button is one of the FM-1's function buttons (Y EDIT, X ENV, A
/// LFO, B FX, up GLO, down SEL, left/right ALGORITHM, L1 ARP, R1 SEQ, START REC, SELECT SAVE). A
/// function button stays down for as long as the Brick button that pressed it is held, also after
/// L2 is let go. R2 pressed while function buttons are held latches them; L2 tapped alone lets
/// every latch go; pressing a latched button's combo again takes it over (let go: it is up).
/// KNOBS (R2 held): Y X B A choose KNOB1-4, up/down turn the chosen one, left/right ALGORITHM,
/// L1/R1 MASTER. KEYS (both held): the four notes' root and shape; START the port menu.
/// NAVIGATE (the slider, or the port menu's mode): PLAY with A SEL, B HOME, X EDIT, Y SAVE.
/// The Pro's sticks turn KNOB1-4 in every layer (with R2: PRESETS, MASTER, ALGORITHM, SELECT);
/// L3/R3 are SEL/SEQ. F1 goes back to the firmwares, F2 latches what is held (or lets go).
/// MENU opens the port menu (help, customize, mode, firmwares, quit).
/// A held D-pad direction repeats, faster the longer it is held when it turns something.
/// (p5) That is the default `Profile`; a firmware's `.controls` file changes any slot of any
/// layer (but L2, R2, MENU and L2+R2+START), and the editor writes it.
/// FM1_CONTROLS=classic: the mapping before the layers (`classic`).
struct Controls {
    classic: bool,
    held: u32,
    /// the matrix id each controller button holds down
    holds: [Option<u8>; NPADS],
    /// how many hold each matrix id down (controller buttons and the latch)
    down: [u8; 41],
    latched: u16,
    /// the focused knob (`KNOBS`)
    knob: usize,
    master: u16,
    root: u8,
    shape: usize,
    /// the button held that repeats: when it fires next, how often it has
    rep: Option<(Pad, Instant, u32)>,
    /// NAVIGATE instead of PLAY
    navigate: bool,
    /// L2 went down alone and nothing was pressed since: let go soon, it lets every latch go
    l2_tap: Option<Instant>,
    /// a modifier is held and nothing was pressed since: the overlay after `MODIFIER_IDLE`
    idle_since: Option<Instant>,
    overlay: bool,
    sticks: [Stick; 2],
    stick_at: Option<Instant>,
    /// KNOB1-4's last turn, for the column's bars: direction, when
    turned: [(i8, Option<Instant>); 4],
    /// (u3) when KNOB1-4 last turned (their stick's ring lights and fades)
    lit: [Option<Instant>; 4],
    /// REC pressed an odd number of times (the port cannot see the firmware's own state)
    rec: bool,
    screen: Screen,
    /// the editor changes NAVIGATE's buttons when nothing is held
    edit_nav: bool,
    /// asked to leave: false back to the firmwares, true quit
    leave: Option<bool>,
    /// the column or what is over the screen changed: draw it again
    dirty: bool,
    /// (testing) clicks sent per encoder, and button presses sent
    sent: [i32; 8],
    presses: u32,
    /// (p5) this firmware's layout, where it is kept, and what the editor last said
    prof: Profile,
    file: ProfileFile,
    edit_note: String,
    /// (p6) the FM-1's panel drawn around a smaller LCD, worked with a highlight (`Panel`)
    panel: bool,
    /// the highlighted control (`panel_ctls`), whether its knob is grabbed (the D-pad turns it)
    cur: usize,
    grab: bool,
    /// note keys B holds down (bit k: KEY0 + k)
    kheld: u32,
    /// a panel move or turn that repeats while its button is held: when next, how often
    prep: Option<(Pad, Instant, u32)>,
    /// the panel's parts that never change, and what each control and line showed when drawn
    pbase: Option<Surf>,
    psig: Vec<u64>,
}

/// (p6) The panel or the big LCD, kept from one firmware to the next (FM1_PANEL=0: the big LCD
/// first).
static PANEL: std::sync::OnceLock<AtomicBool> = std::sync::OnceLock::new();

fn panel_flag() -> &'static AtomicBool {
    PANEL.get_or_init(|| AtomicBool::new(std::env::var("FM1_PANEL").map_or(true, |v| v != "0")))
}

/// (u1) The mode kept from one firmware to the next where there is no slider.
static NAVIGATE: AtomicBool = AtomicBool::new(false);

fn bit(pad: Pad) -> u32 {
    1 << pad as u32
}

impl Controls {
    fn new(file: ProfileFile) -> Controls {
        let prof = file.load();
        let navigate = evin::slider_navigate().unwrap_or_else(|| NAVIGATE.load(Ordering::Relaxed));
        Controls {
            classic: std::env::var("FM1_CONTROLS").is_ok_and(|v| v == "classic"),
            held: 0,
            holds: [None; NPADS],
            down: [0; 41],
            latched: 0,
            knob: 1,
            // (the machine's MASTER pot as it starts)
            master: 900,
            root: prof.root,
            shape: prof.shape,
            rep: None,
            navigate,
            l2_tap: None,
            idle_since: None,
            overlay: false,
            sticks: [Stick::default(); 2],
            stick_at: None,
            turned: [(0, None); 4],
            lit: [None; 4],
            rec: false,
            screen: Screen::Live,
            edit_nav: navigate,
            leave: None,
            dirty: true,
            sent: [0; 8],
            presses: 0,
            prof,
            file,
            edit_note: String::new(),
            panel: panel_flag().load(Ordering::Relaxed),
            // (MASTER's neighbour SELECT first: the knob most firmwares browse with)
            cur: 1,
            grab: false,
            kheld: 0,
            prep: None,
            pbase: None,
            psig: Vec::new(),
        }
    }

    fn layer_for(&self, navigate: bool) -> Layer {
        match (self.held & bit(Pad::L2) != 0, self.held & bit(Pad::R2) != 0) {
            (true, true) => Layer::Keys,
            (true, false) => Layer::Function,
            (false, true) => Layer::Knobs,
            (false, false) if navigate => Layer::Navigate,
            (false, false) => Layer::Play,
        }
    }

    fn layer(&self) -> Layer {
        self.layer_for(self.navigate)
    }

    /// The panel key note button `i` (of Y B A X) plays: keys past G5 an octave lower.
    fn note(&self, i: usize) -> u8 {
        let mut key = self.root + SHAPES[self.shape].1[i];
        while key >= NKEYS {
            key -= 12;
        }
        KEY0 + key
    }

    fn press(&mut self, id: u8, out: &mut Vec<Action>) {
        self.down[id as usize] += 1;
        if self.down[id as usize] == 1 {
            self.presses += 1;
            out.push(Action::Key { id, down: true });
        }
        self.dirty |= id < KEY0;
    }

    fn release(&mut self, id: u8, out: &mut Vec<Action>) {
        if self.down[id as usize] > 0 {
            self.down[id as usize] -= 1;
            if self.down[id as usize] == 0 {
                out.push(Action::Key { id, down: false });
            }
        }
        self.dirty |= id < KEY0;
    }

    fn turn(&mut self, enc: u8, clicks: i32, out: &mut Vec<Action>) {
        self.sent[enc as usize] += clicks;
        out.push(Action::Enc { enc, clicks });
        // (p6) the panel's pointer turns with it
        self.dirty |= self.panel;
        if (2..=5).contains(&enc) {
            let k = enc as usize - 2;
            // (the column only when the bar changes: a stick turns up to 40 times a second)
            if self.turned[k].0 != clicks.signum() as i8 || self.turned[k].1.is_none() {
                self.dirty = true;
            }
            self.turned[k] = (clicks.signum() as i8, Some(Instant::now()));
            self.lit[k] = self.turned[k].1;
        }
    }

    /// The matrix id held while `pad` is (a button let go in another layer than it was pressed
    /// in lets go what it pressed).
    fn hold(&mut self, pad: Pad, id: u8, out: &mut Vec<Action>) {
        if let Some(old) = self.holds[pad as usize].replace(id) {
            self.release(old, out);
        }
        self.press(id, out);
    }

    /// Something was pressed: no tap of L2, no overlay.
    fn touched(&mut self) {
        (self.l2_tap, self.idle_since) = (None, None);
        if self.overlay {
            (self.overlay, self.dirty) = (false, true);
        }
    }

    fn set_mode(&mut self, navigate: bool, why: &str) {
        if self.navigate != navigate {
            eprintln!("Controls: {} ({why})", if navigate { "NAVIGATE" } else { "PLAY" });
        }
        (self.navigate, self.edit_nav, self.dirty) = (navigate, navigate, true);
        NAVIGATE.store(navigate, Ordering::Relaxed);
    }

    /// A button of the controller went down or up.
    fn event(&mut self, pad: Pad, down: bool, now: Instant, out: &mut Vec<Action>) {
        self.held = if down { self.held | bit(pad) } else { self.held & !bit(pad) };
        if self.classic {
            return self.classic(pad, down, out);
        }
        // the menu, the help and the editor take every press while they are shown; a release
        // still lets go what its button held before
        if down && self.screen != Screen::Live {
            return self.screen_input(pad);
        }
        match pad {
            Pad::L2 | Pad::R2 => return self.modifier(pad, down, now, out),
            Pad::Menu => {
                if down {
                    self.open_menu();
                }
                return;
            }
            _ => {}
        }
        if !down {
            if let Some(id) = self.holds[pad as usize].take() {
                self.release(id, out);
            }
            if self.rep.is_some_and(|r| r.0 == pad) {
                self.rep = None;
            }
            if self.prep.is_some_and(|r| r.0 == pad) {
                self.prep = None;
            }
            self.dirty |= self.panel;
            return;
        }
        self.touched();
        let layer = self.layer();
        if self.panel && matches!(layer, Layer::Play | Layer::Navigate) && matches!(pad, Pad::Up | Pad::Down | Pad::Left | Pad::Right | Pad::A | Pad::B | Pad::X | Pad::Y) {
            return self.panel_input(pad, now, out);
        }
        // (the port menu without a MENU button, or where the system keeps that button)
        if layer == Layer::Keys && pad == Pad::Start {
            return self.open_menu();
        }
        let Some(slot) = slot_of(pad) else { return };
        let bind = self.prof.map[layer as usize][slot];
        match bind {
            Bind::None => {}
            Bind::Button(id) => {
                if id == REC {
                    (self.rec, self.dirty) = (!self.rec, true);
                }
                if self.latched & 1 << id != 0 {
                    // (its combo again: the press takes the latch's hold over, so letting go
                    // lets the button up)
                    self.latched &= !(1 << id);
                    self.holds[pad as usize] = Some(id);
                    self.dirty = true;
                    eprintln!("Controls: {} unlatched (held by {pad:?})", BUTTONS[id as usize]);
                } else {
                    self.hold(pad, id, out);
                }
            }
            Bind::Key(k) => self.hold(pad, KEY0 + k.min(NKEYS - 1), out),
            Bind::Note(i) => {
                let id = self.note(i as usize & 3);
                self.hold(pad, id, out);
            }
            Bind::Focus(k) => (self.knob, self.dirty) = (k as usize % KNOBS.len(), true),
            Bind::Menu => self.open_menu(),
            Bind::Back => self.leave = Some(false),
            Bind::Latch => {
                if !self.latch_held(out) {
                    self.unlatch_all(out);
                }
            }
            Bind::Unlatch => self.unlatch_all(out),
            Bind::Mode => self.set_mode(!self.navigate, "a button"),
            _ => {
                self.step(bind, 1, out);
                self.rep = Some((pad, now + Duration::from_millis(320), 0));
            }
        }
    }

    /// L2 or R2 went down or up.
    fn modifier(&mut self, pad: Pad, down: bool, now: Instant, out: &mut Vec<Action>) {
        (self.rep, self.dirty, self.overlay) = (None, true, false);
        if down {
            if pad == Pad::R2 && self.prof.latch {
                self.latch_held(out);
            }
            self.l2_tap = (pad == Pad::L2 && self.held & bit(Pad::R2) == 0).then_some(now);
            self.idle_since = Some(now);
        } else {
            if pad == Pad::L2 && self.l2_tap.take().is_some_and(|t| now.duration_since(t) < MODIFIER_IDLE) && self.latched != 0 {
                eprintln!("Controls: L2 tapped: every latch let go");
                self.unlatch_all(out);
            }
            self.idle_since = (self.held & (bit(Pad::L2) | bit(Pad::R2)) != 0).then_some(now);
        }
    }

    /// The function buttons held by Brick buttons latch (their Brick buttons no longer hold
    /// them). False: none was held.
    fn latch_held(&mut self, out: &mut Vec<Action>) -> bool {
        let mut any = false;
        for p in 0..NPADS {
            let Some(id) = self.holds[p].filter(|&id| id < KEY0) else { continue };
            self.holds[p] = None;
            any = true;
            if self.latched & 1 << id != 0 {
                // (latched already: the latch keeps it down)
                self.release(id, out);
            } else {
                self.latched |= 1 << id;
                eprintln!("Controls: {} latched", BUTTONS[id as usize]);
            }
        }
        self.dirty |= any;
        any
    }

    fn unlatch_all(&mut self, out: &mut Vec<Action>) {
        let latched = std::mem::take(&mut self.latched);
        for id in (0..14).filter(|id| latched >> id & 1 != 0) {
            self.release(id, out);
        }
        let keys = std::mem::take(&mut self.kheld);
        for k in (0..NKEYS).filter(|k| keys >> k & 1 != 0) {
            self.release(KEY0 + k, out);
        }
        self.dirty = true;
    }

    fn open_menu(&mut self) {
        (self.screen, self.rep, self.overlay, self.dirty) = (Screen::Menu(0), None, false, true);
        eprintln!("Controls: port menu");
    }

    /// One step of a control that turns or moves (pressed, repeated while held, or a stick's
    /// click: `sign` its direction).
    fn step(&mut self, bind: Bind, sign: i8, out: &mut Vec<Action>) {
        let master = |c: &mut Controls, d: i32, out: &mut Vec<Action>| {
            let value = (c.master as i32 + d * 16).clamp(0, 1023) as u16;
            if value != c.master {
                c.master = value;
                out.push(Action::Adc { ch: POT_ADC, value });
                c.dirty = true;
            }
        };
        match bind {
            Bind::Enc(e, d) => self.turn(e, (d * sign) as i32, out),
            Bind::Master(d) => master(self, (d * sign) as i32, out),
            Bind::Knob(d) => {
                self.knob = (self.knob as i32 + d as i32).clamp(0, KNOBS.len() as i32 - 1) as usize;
                self.dirty = true;
            }
            Bind::Turn(d) => match KNOBS[self.knob].1 {
                Some(enc) => self.turn(enc, (d * sign) as i32, out),
                None => master(self, (d * sign) as i32, out),
            },
            Bind::Root(d) => {
                self.root = (self.root as i32 + d as i32).clamp(0, NKEYS as i32 - 1) as u8;
                self.dirty = true;
            }
            Bind::Shape(d) => {
                self.shape = (self.shape as i32 + d as i32).rem_euclid(SHAPES.len() as i32) as usize;
                self.dirty = true;
            }
            _ => {}
        }
    }

    /// Once a pass of the SDL thread's loop: the overlay's time, the sticks, a held button that
    /// turns or moves repeats from 320 ms on. The emulator turns an encoder a click in 8 ms (four
    /// quadrature states 2 ms apart) and keeps the clicks it has not turned yet, so it loses none;
    /// what a firmware makes of them is its own matter, and sets the rates (docs/changes-from-upstream.md
    /// section 16):
    /// - PRESETS: a click every 120 ms, no faster (`presets_repeat_ms` in a `.controls` file).
    ///   Baud Girl loads a preset per click and counted every click down to 80 ms apart, 28 of 30
    ///   at 66 ms, 19 of 30 at 33 ms.
    /// - SELECT: every 100 ms, after five clicks every 60 ms.
    /// - a knob (R2) or the pot: every 100 ms, after five every 60 ms, after ten more every 33 ms
    ///   (both firmwares scale a knob's steps by how fast it turns themselves).
    /// - (u1) a stick: 2 to 40 clicks a second by deflection past the dead zone (PRESETS no faster
    ///   than its repeat).
    /// The focus, the root and the shape move every 160 ms.
    fn tick(&mut self, now: Instant, axes: [i16; 4], out: &mut Vec<Action>) {
        let dt = self.stick_at.map_or(0.0, |t| now.duration_since(t).as_secs_f32()).min(0.1);
        self.stick_at = Some(now);
        if self.classic {
            return;
        }
        if self.screen == Screen::Edit(Edit::Capture) {
            // (a stick pushed far chooses its axis)
            if let Some(i) = (0..4).find(|&i| axes[i].unsigned_abs() > 20_000) {
                let slot = STICK0 + (i / 2) * 2 + (1 - i % 2);
                self.choose(self.layer_for(self.edit_nav) as usize, slot);
            }
            return;
        }
        if self.screen != Screen::Live {
            return;
        }
        if let Some(t) = self.idle_since {
            if !self.overlay && now.duration_since(t) >= MODIFIER_IDLE && !matches!(self.layer(), Layer::Play | Layer::Navigate) {
                (self.overlay, self.dirty) = (true, true);
            }
        }
        for k in 0..4 {
            if self.turned[k].1.is_some_and(|t| now.duration_since(t) > Duration::from_millis(600)) {
                (self.turned[k], self.dirty) = ((0, None), true);
            }
        }
        self.sticks(dt, axes, out);
        self.panel_tick(now, out);
        let Some((pad, at, n)) = self.rep else { return };
        if now < at {
            return;
        }
        let Some(slot) = slot_of(pad) else { return };
        let bind = self.prof.map[self.layer() as usize][slot];
        if !bind.repeats() {
            self.rep = None;
            return;
        }
        self.step(bind, 1, out);
        let gap = match (bind, n) {
            (Bind::Enc(ENC_PRESETS, _), _) => self.prof.presets_ms,
            (Bind::Enc(ENC_SELECT, _), 0..=4) => 100,
            (Bind::Enc(ENC_SELECT, _), _) => 60,
            (Bind::Enc(..) | Bind::Master(_) | Bind::Turn(_), 0..=4) => 100,
            (Bind::Enc(..) | Bind::Master(_) | Bind::Turn(_), 5..=14) => 60,
            (Bind::Enc(..) | Bind::Master(_) | Bind::Turn(_), _) => 33,
            _ => 160,
        };
        self.rep = Some((pad, now + Duration::from_millis(gap), n + 1));
    }

    /// (u1) The sticks as rate encoders (`Stick`).
    fn sticks(&mut self, dt: f32, axes: [i16; 4], out: &mut Vec<Action>) {
        let dz = self.prof.deadzone as f32 / 100.0;
        let layer = self.layer() as usize;
        for s in 0..2 {
            let (h, v) = (axes[2 * s] as f32 / 32767.0, -(axes[2 * s + 1] as f32) / 32767.0);
            let Stick { mut owner, mut acc } = self.sticks[s];
            if owner.is_none() {
                if v.abs() <= dz && h.abs() <= dz {
                    continue;
                }
                (owner, acc) = (Some(if v.abs() >= h.abs() { 0 } else { 1 }), 1.0);
                self.touched();
            } else if v.abs().max(h.abs()) < dz * 0.7 {
                self.sticks[s] = Stick::default();
                continue;
            }
            let axis = owner.unwrap_or(0);
            let val = if axis == 0 { v } else { h };
            if val.abs() > dz {
                let f = ((val.abs() - dz) / (1.0 - dz)).clamp(0.0, 1.0);
                let bind = self.prof.map[layer][STICK0 + 2 * s + axis];
                let mut rate = 2.0 + 38.0 * f * f;
                if let Bind::Enc(ENC_PRESETS, _) = bind {
                    rate = rate.min(1000.0 / self.prof.presets_ms as f32);
                }
                acc += rate * dt;
                let mut n = 0;
                while acc >= 1.0 && n < 4 {
                    acc -= 1.0;
                    n += 1;
                    self.step(bind, if val < 0.0 { -1 } else { 1 }, out);
                }
                acc = acc.min(1.0);
            }
            self.sticks[s] = Stick { owner, acc };
        }
    }

    /// The mapping before the layers (FM1_CONTROLS=classic): D-pad left/right SELECT, up/down
    /// PRESETS, X/Y two notes, A HOME, B EDIT, L1 FX, R1 SAVE, START PLAY.
    fn classic(&mut self, pad: Pad, down: bool, out: &mut Vec<Action>) {
        let id = match pad {
            Pad::A => 8,
            Pad::B => 6,
            Pad::X => 21,
            Pad::Y => 25,
            Pad::L1 => 2,
            Pad::R1 => 9,
            Pad::Start => 12,
            Pad::Select | Pad::F1 if down => {
                self.leave = Some(false);
                return;
            }
            Pad::Left | Pad::Right | Pad::Up | Pad::Down if down => {
                let (enc, clicks) = match pad {
                    Pad::Left => (ENC_SELECT, -1),
                    Pad::Right => (ENC_SELECT, 1),
                    Pad::Up => (ENC_PRESETS, 1),
                    _ => (ENC_PRESETS, -1),
                };
                return self.turn(enc, clicks, out);
            }
            _ => return,
        };
        if down {
            self.presses += 1;
        }
        out.push(Action::Key { id, down });
    }

    // ---- (u1) the port menu and the help ----

    fn screen_input(&mut self, pad: Pad) {
        self.dirty = true;
        match self.screen {
            Screen::Menu(sel) => match pad {
                Pad::Up => self.screen = Screen::Menu(sel.saturating_sub(1)),
                Pad::Down => self.screen = Screen::Menu((sel + 1).min(MENU_ROWS - 1)),
                Pad::A => match sel {
                    0 => self.screen = Screen::Help(self.layer() as usize),
                    1 => self.open_editor(),
                    2 => self.set_mode(!self.navigate, "the port menu"),
                    3 => {
                        (self.panel, self.grab, self.prep) = (!self.panel, false, None);
                        panel_flag().store(self.panel, Ordering::Relaxed);
                        eprintln!("Controls: {}", if self.panel { "panel" } else { "big LCD" });
                    }
                    4 => self.leave = Some(false),
                    5 => self.leave = Some(true),
                    _ => self.screen = Screen::Live,
                },
                Pad::F1 => self.leave = Some(false),
                Pad::B | Pad::Menu | Pad::Start | Pad::Select => self.screen = Screen::Live,
                _ => {}
            },
            Screen::Help(l) => match pad {
                Pad::Left | Pad::L1 | Pad::Up => self.screen = Screen::Help((l + LAYERS.len() - 1) % LAYERS.len()),
                Pad::Right | Pad::R1 | Pad::Down => self.screen = Screen::Help((l + 1) % LAYERS.len()),
                Pad::Y => self.open_editor(),
                Pad::B | Pad::A => self.screen = Screen::Menu(0),
                Pad::Menu | Pad::Start | Pad::Select => self.screen = Screen::Live,
                _ => {}
            },
            Screen::Edit(_) => self.edit_input(pad),
            Screen::Live => {}
        }
    }

    // ---- (p5) the editor ----

    fn open_editor(&mut self) {
        self.screen = Screen::Edit(Edit::Menu(0));
        self.edit_nav = self.navigate;
        self.edit_note = match &self.file.path {
            Some(p) if p.exists() => format!("This firmware has its own layout: {}", p.file_name().unwrap_or_default().to_string_lossy()),
            Some(_) => "This firmware uses the default layout.".into(),
            None => "No save folder: changes last until the firmware is left.".into(),
        };
        (self.rep, self.dirty) = (None, true);
        eprintln!("Controls: editor opened");
    }

    fn save_profile(&mut self) {
        if let Err(error) = self.file.save(&self.prof) {
            self.edit_note = format!("Could not write the layout: {error}");
            eprintln!("Controls: {}", self.edit_note);
        }
    }

    /// The list of controls for a layer's slot.
    fn choose(&mut self, layer: usize, slot: usize) {
        let now = self.prof.map[layer][slot];
        let choices = bind_choices(slot >= STICK0);
        let sel = choices.iter().position(|(_, b)| *b == now).unwrap_or(0);
        self.edit_note = format!("{} in {}: choose what it does. A: take it, B: back.", SLOT_KEYS[slot], LAYER_TITLES[layer]);
        self.screen = Screen::Edit(Edit::Choose { layer, slot, sel, top: sel.saturating_sub(CHOOSE_ROWS / 2) });
        self.dirty = true;
    }

    fn edit_input(&mut self, pad: Pad) {
        self.dirty = true;
        let Screen::Edit(edit) = self.screen else { return };
        let next = match edit {
            Edit::Menu(sel) => match pad {
                Pad::Up => Edit::Menu(sel.saturating_sub(1)),
                Pad::Down => Edit::Menu((sel + 1).min(EDIT_ROWS.len() - 1)),
                Pad::Left | Pad::Right | Pad::A if (1..=4).contains(&sel) => {
                    let d: i64 = if pad == Pad::Left { -1 } else { 1 };
                    match sel {
                        1 => {
                            self.edit_nav = !self.edit_nav;
                            self.edit_note = format!("Change a button changes {} when nothing is held.", if self.edit_nav { "NAVIGATE" } else { "PLAY" });
                        }
                        2 => {
                            self.prof.presets_ms = (self.prof.presets_ms as i64 + 10 * d).clamp(40, 1000) as u64;
                            self.save_profile();
                            self.edit_note = format!("PRESETS held: a step every {} ms. Saved.", self.prof.presets_ms);
                        }
                        3 => {
                            self.prof.latch = !self.prof.latch;
                            self.save_profile();
                            self.edit_note = format!("R2 {} the function buttons you hold. Saved.", if self.prof.latch { "latches" } else { "no longer latches" });
                        }
                        _ => {
                            self.prof.deadzone = (self.prof.deadzone as i64 + 5 * d).clamp(5, 80) as u8;
                            self.save_profile();
                            self.edit_note = format!("The sticks start turning past {} % of their way. Saved.", self.prof.deadzone);
                        }
                    }
                    Edit::Menu(sel)
                }
                Pad::A => match sel {
                    0 => {
                        self.edit_note = format!("Press the button to change (or push a stick). Hold L2, R2 or both first for those layers; nothing held is {}. MENU: back.", if self.edit_nav { "NAVIGATE" } else { "PLAY" });
                        Edit::Capture
                    }
                    5 => {
                        (self.prof.root, self.prof.shape) = (self.root, self.shape);
                        self.save_profile();
                        self.edit_note = format!("The four notes start at {} {} from now on. Saved.", key_name(self.root), SHAPES[self.shape].0);
                        Edit::Menu(sel)
                    }
                    6 => Edit::ConfirmReset,
                    _ => return self.close_editor(),
                },
                Pad::B | Pad::Menu => return self.close_editor(),
                _ => Edit::Menu(sel),
            },
            Edit::Capture => match pad {
                Pad::Menu => {
                    self.edit_note.clear();
                    Edit::Menu(0)
                }
                // (they choose the layer)
                Pad::L2 | Pad::R2 => Edit::Capture,
                _ => {
                    let layer = self.layer_for(self.edit_nav) as usize;
                    match slot_of(pad) {
                        Some(10) if LAYERS[layer] == Layer::Keys => {
                            self.edit_note = "L2+R2+START always opens the port menu. Press another button.".into();
                            Edit::Capture
                        }
                        Some(slot) => return self.choose(layer, slot),
                        None => Edit::Capture,
                    }
                }
            },
            Edit::Choose { layer, slot, sel, top } => {
                let choices = bind_choices(slot >= STICK0);
                let last = choices.len() - 1;
                let group = |i: usize| choices[i].0;
                let sel = match pad {
                    Pad::Up => sel.saturating_sub(1),
                    Pad::Down => (sel + 1).min(last),
                    Pad::L1 => sel.saturating_sub(CHOOSE_ROWS),
                    Pad::R1 => (sel + CHOOSE_ROWS).min(last),
                    // (to the first of the group before or after)
                    Pad::Left => {
                        let mut i = sel;
                        while i > 0 && group(i - 1) == group(sel) {
                            i -= 1;
                        }
                        if i > 0 {
                            i -= 1;
                            while i > 0 && group(i - 1) == group(i) {
                                i -= 1;
                            }
                        }
                        i
                    }
                    Pad::Right => (sel..=last).find(|&i| group(i) != group(sel)).unwrap_or(sel),
                    Pad::A => {
                        let bind = choices[sel].1;
                        self.prof.map[layer][slot] = bind;
                        self.save_profile();
                        let default = Profile::default_map()[layer][slot] == bind;
                        self.edit_note = format!("{} in {} is now {}{}. Saved.", SLOT_KEYS[slot], LAYER_TITLES[layer], bind.name(), if default { " (the default)" } else { "" });
                        self.screen = Screen::Edit(Edit::Menu(0));
                        return;
                    }
                    Pad::B | Pad::Menu => {
                        self.edit_note.clear();
                        self.screen = Screen::Edit(Edit::Menu(0));
                        return;
                    }
                    _ => sel,
                };
                let top = if sel < top { sel } else if sel >= top + CHOOSE_ROWS { sel + 1 - CHOOSE_ROWS } else { top };
                Edit::Choose { layer, slot, sel, top }
            }
            Edit::ConfirmReset => match pad {
                Pad::A => {
                    self.prof = Profile::default();
                    self.save_profile();
                    (self.root, self.shape) = (self.prof.root, self.prof.shape);
                    self.edit_note = "Back to the default layout (labels too). The file is removed.".into();
                    Edit::Menu(0)
                }
                _ => {
                    self.edit_note.clear();
                    Edit::Menu(6)
                }
            },
        };
        self.screen = Screen::Edit(next);
    }

    fn close_editor(&mut self) {
        (self.screen, self.dirty) = (Screen::Menu(1), true);
        self.edit_note.clear();
        eprintln!("Controls: editor closed");
    }

    /// A control as the screen writes it: with its label if it has one.
    fn describe(&self, bind: Bind) -> String {
        let name = match bind {
            Bind::Note(i) => format!("note{} {}", i + 1, key_name(self.note(i as usize & 3) - KEY0)),
            Bind::Focus(k) => KNOBS[k as usize % 6].0.to_string(),
            Bind::Turn(d) => format!("turn {}{}", KNOBS[self.knob].0, if d < 0 { "-" } else { "+" }),
            Bind::Back => "firmwares".into(),
            Bind::Latch => "latch held".into(),
            Bind::Mode => "PLAY/NAVIGATE".into(),
            _ => bind.name(),
        };
        match bind.control().and_then(|c| self.prof.label(c)) {
            Some(label) => format!("{name} {label}"),
            None => name,
        }
    }

    /// (u1) A layer's slots as the column lists them: pairs that turn one thing both ways in
    /// one row ("PRESETS" on up/down), the four notes in one row, the rest a cell each, two cells
    /// to a row where they fit.
    fn rows(&self, layer: Layer) -> Vec<Vec<(Pict, String, gfx::Rgb, bool)>> {
        let map = &self.prof.map[layer as usize];
        let mut rows: Vec<Vec<(Pict, String, gfx::Rgb, bool)>> = Vec::new();
        let cell = |slot: usize, b: Bind| (Pict::of(&[slot]), self.describe(b), b.color(), b == Bind::Focus(self.knob as u8));
        let both = |a: Bind, b: Bind| -> Option<String> {
            match (a, b) {
                (Bind::Enc(x, d), Bind::Enc(y, e)) if x == y && d == -e => Some(match self.prof.label(ENC_NAMES[x as usize]) {
                    Some(l) => format!("{} {l}", ENC_NAMES[x as usize]),
                    None => ENC_NAMES[x as usize].into(),
                }),
                (Bind::Master(d), Bind::Master(e)) if d == -e => Some("MASTER".into()),
                (Bind::Turn(d), Bind::Turn(e)) if d == -e => Some(format!("turn {}", KNOBS[self.knob].0)),
                (Bind::Root(d), Bind::Root(e)) if d == -e && d.abs() == 1 => Some("root key".into()),
                (Bind::Root(d), Bind::Root(e)) if d == -e => Some("root octave".into()),
                (Bind::Shape(d), Bind::Shape(e)) if d == -e => Some("shape".into()),
                _ => None,
            }
        };
        let mut push = |rows: &mut Vec<Vec<(Pict, String, gfx::Rgb, bool)>>, cells: Vec<(Pict, String, gfx::Rgb, bool)>| {
            // (two cells share a row when both fit: a picture and up to 5 letters each)
            if cells.len() == 2 && cells.iter().all(|c| c.1.chars().count() <= 5) {
                rows.push(cells);
            } else {
                rows.extend(cells.into_iter().map(|c| vec![c]));
            }
        };
        let pair = |rows: &mut Vec<Vec<(Pict, String, gfx::Rgb, bool)>>, push: &mut dyn FnMut(&mut Vec<Vec<(Pict, String, gfx::Rgb, bool)>>, Vec<(Pict, String, gfx::Rgb, bool)>), a: usize, b: usize| {
            if !slot_shown(a) {
                return;
            }
            match both(map[a], map[b]) {
                Some(text) => rows.push(vec![(Pict::of(&[a, b]), text, map[a].color(), false)]),
                None => push(rows, [a, b].iter().filter(|&&s| map[s] != Bind::None).map(|&s| cell(s, map[s])).collect()),
            }
        };
        pair(&mut rows, &mut push, 0, 1);
        pair(&mut rows, &mut push, 2, 3);
        // the face buttons, in the order Y X A B (clockwise, EDIT ENV LFO FX), or Y X B A where
        // they choose KNOB1-4
        let face = if layer == Layer::Knobs { [7, 6, 5, 4] } else { [7, 6, 4, 5] };
        if face.iter().all(|&s| matches!(map[s], Bind::Note(_))) {
            rows.push(vec![(Pict::of(&face), "notes".into(), gfx::AMBER, false)]);
        } else {
            for s in face {
                if map[s] != Bind::None {
                    rows.push(vec![cell(s, map[s])]);
                }
            }
        }
        pair(&mut rows, &mut push, 8, 9);
        push(&mut rows, [10, 11].iter().filter(|&&s| map[s] != Bind::None).map(|&s| cell(s, map[s])).collect());
        pair(&mut rows, &mut push, 12, 13);
        rows
    }

    /// The column right of the LCD: what the buttons do in the layer that is held.
    fn draw_side(&self, s: &mut Surf) {
        use gfx::{AMBER, BLUE, DIM, FG, GREEN, SEL};
        s.clear([12, 18, 20]);
        if self.classic {
            let mut y = 10;
            for label in ["D-PAD", "SELECT", "PRESET", "", "X/Y NOTES", "A HOME", "B EDIT", "L FX", "R SAVE", "START PLAY", "", "SELECT", "FIRMWARE"] {
                s.text(8, y, 3, FG, label);
                y += 30;
            }
            return;
        }
        let layer = self.layer();
        let color = match layer {
            Layer::Play => GREEN,
            Layer::Function => AMBER,
            Layer::Navigate | Layer::Knobs => BLUE,
            Layer::Keys => gfx::RED,
        };
        let title = LAYER_NAMES[layer as usize];
        s.round(8, 8, title.len() as i32 * 16 + 20, 34, color);
        s.text(18, 17, 2, [0, 0, 0], title);
        s.text(title.len() as i32 * 16 + 38, 17, 2, DIM, &gfx::fit(&self.file.firmware, (230 - title.len() * 16) / 16));
        let mut y = 54;
        let row = |s: &mut Surf, y: &mut i32, cells: &[(Pict, String, gfx::Rgb, bool)]| {
            let mut x = 8;
            for (pict, text, color, sel) in cells {
                if *sel {
                    s.rect(0, *y - 4, SIDE_W as i32, 32, SEL);
                }
                pict.draw(s, x, *y, *color);
                let room = if cells.len() == 2 { 5 } else { 13 };
                s.text(x + 34, *y + 6, 2, *color, &gfx::fit(text, room));
                x += 34 + 16 * room as i32 + 8;
            }
            *y += 34;
        };
        for cells in self.rows(layer) {
            row(s, &mut y, &cells);
        }
        let map = &self.prof.map[layer as usize];
        // the Pro's sticks
        if PRO.load(Ordering::Relaxed) {
            s.text(8, y + 2, 2, DIM, "STICKS");
            y += 24;
            for st in 0..2 {
                let cells: Vec<_> = (0..2).map(|a| STICK0 + st * 2 + a).filter(|&sl| map[sl] != Bind::None).map(|sl| {
                    let b = map[sl];
                    let name = match b {
                        Bind::Enc(e, _) if ENC_NAMES[e as usize].len() <= 6 => ENC_NAMES[e as usize].to_string(),
                        Bind::Enc(e, _) => ENC_SHORT[e as usize].to_string(),
                        Bind::Master(_) => "MASTER".into(),
                        Bind::Turn(_) => KNOBS[self.knob].0.to_string(),
                        _ => b.short(),
                    };
                    (Pict::of(&[sl]), name, b.color(), false)
                }).collect();
                if !cells.is_empty() {
                    // (sticks always two to a row: names cut to five letters)
                    let mut x = 8;
                    for (pict, text, color, _) in &cells {
                        pict.draw(s, x, y, *color);
                        s.text(x + 30, y + 6, 2, *color, &gfx::fit(text, 6));
                        x += 124;
                    }
                    y += 34;
                }
            }
            // KNOB1-4's last turn
            for k in 0..4 {
                let x = 8 + k as i32 * 62;
                s.rect(x, y + 4, 52, 8, [44, 56, 58]);
                match self.turned[k] {
                    (d, Some(_)) if d > 0 => s.rect(x + 26, y + 4, 26, 8, BLUE),
                    (d, Some(_)) if d < 0 => s.rect(x, y + 4, 26, 8, BLUE),
                    _ => {}
                }
                s.text(x, y + 16, 1, DIM, &format!("K{}", k + 1));
            }
            y += 32;
        }
        if evin::KEYS.load(Ordering::Relaxed) && (map[14] != Bind::None || map[15] != Bind::None) {
            let cells: Vec<_> = [14, 15].iter().filter(|&&sl| map[sl] != Bind::None).map(|&sl| (Pict::of(&[sl]), map[sl].short(), map[sl].color(), false)).collect();
            row(s, &mut y, &cells);
        }
        if matches!(layer, Layer::Play | Layer::Navigate) {
            s.text(8, y + 2, 2, DIM, "HOLD");
            y += 24;
            row(s, &mut y, &[(Pict::Shoulder(4), "FUNCTION".into(), FG, false)]);
            row(s, &mut y, &[(Pict::Shoulder(8), "KNOBS + ALGO".into(), FG, false)]);
            row(s, &mut y, &[(Pict::Small(2), "MENU".into(), DIM, false)]);
        } else if layer == Layer::Knobs {
            // the pot's place
            s.text(8, y + 2, 2, DIM, "MASTER");
            s.rect(8, y + 22, 240, 10, SEL);
            s.rect(8, y + 22, self.master as i32 * 240 / 1023, 10, if KNOBS[self.knob].1.is_none() { BLUE } else { DIM });
        } else if layer == Layer::Keys {
            s.text(8, y + 2, 2, FG, &format!("root {}  {}", key_name(self.root), SHAPES[self.shape].0));
        }
        self.draw_strip(s);
    }

    /// (u1) The column's foot: what is latched and held, and the 27 keys with the four that Y B A
    /// X play lit.
    fn draw_strip(&self, s: &mut Surf) {
        use gfx::{AMBER, DIM, GREEN};
        let latched: Vec<&str> = (0..14).filter(|id| self.latched >> id & 1 != 0).map(|id| BUTTONS[id]).collect();
        let held: Vec<&str> = (0..14).filter(|&id| self.down[id] > 0 && self.latched >> id & 1 == 0).map(|id| BUTTONS[id]).collect();
        let mut y = SCREEN_H as i32 - 128;
        if !latched.is_empty() {
            s.text(8, y, 2, AMBER, &gfx::fit(&format!("latched {}", latched.join(" ")), 15));
        } else {
            s.text(8, y, 2, DIM, "nothing latched");
        }
        y += 20;
        if !held.is_empty() {
            s.text(8, y, 2, GREEN, &gfx::fit(&format!("held {}", held.join(" ")), 15));
        }
        if self.rec {
            s.text(SIDE_W as i32 - 8 - 3 * 16, y, 2, gfx::RED, "REC");
        }
        y = SCREEN_H as i32 - 82;
        let lit: Vec<u8> = (0..4).map(|i| self.note(i) - KEY0).collect();
        let black = |key: u8| matches!((53 + key) % 12, 1 | 3 | 6 | 8 | 10);
        let mut x = 8;
        let mut whites = Vec::new();
        for key in (0..NKEYS).filter(|&k| !black(k)) {
            let color = if lit.contains(&key) { AMBER } else { [205, 212, 210] };
            s.rect(x, y, 14, 52, color);
            whites.push((key, x));
            x += 15;
        }
        for (key, x) in whites {
            if key + 1 < NKEYS && black(key + 1) {
                let color = if lit.contains(&(key + 1)) { AMBER } else { [24, 28, 30] };
                s.rect(x + 9, y, 11, 32, [0, 0, 0]);
                s.rect(x + 10, y, 9, 31, color);
            }
        }
        let names: Vec<String> = (0..4).map(|i| key_name(self.note(i) - KEY0)).collect();
        s.text(8, SCREEN_H as i32 - 22, 1, DIM, "F3");
        s.text(240 - 16, SCREEN_H as i32 - 22, 1, DIM, "G5");
        let line = names.join(" ");
        s.text((SIDE_W as i32 - line.len() as i32 * 8) / 2, SCREEN_H as i32 - 24, 1, AMBER, &line);
    }

    /// (u1) The Brick drawn with what each button does in `layer` (the overlay, the help).
    fn diagram(&self, s: &mut Surf, x0: i32, layer: Layer) {
        use gfx::{AMBER, DIM, FG};
        let map = &self.prof.map[layer as usize];
        let label = |slot: usize| -> (String, gfx::Rgb) {
            let b = map[slot];
            let text = match b {
                Bind::Note(i) => key_name(self.note(i as usize & 3) - KEY0),
                _ => b.short(),
            };
            (if b == Bind::None { String::new() } else { text }, b.color())
        };
        let center = |s: &mut Surf, cx: i32, y: i32, scale: i32, c: gfx::Rgb, t: &str| {
            let t = gfx::fit(t, 9);
            s.text(cx - t.chars().count() as i32 * 4 * scale, y, scale, c, &t);
        };
        let (title, color, text): (&str, gfx::Rgb, &str) = match layer {
            Layer::Play => ("PLAY", gfx::GREEN, "Nothing held: the D-pad turns PRESETS and SELECT, the face buttons play the four notes. MENU: the port menu. F1: back to the firmwares."),
            Layer::Navigate => ("NAVIGATE", gfx::BLUE, "The slider's other position (or the port menu's mode): the face buttons work the firmware's menus (A enter, B back) instead of playing notes. Customize changes it per firmware."),
            Layer::Function => ("FUNCTION", AMBER, "A button stays down while you hold it, even after you let go of L2. Keep one down and press R2: it latches (amber). Tap L2 alone to let every latch go."),
            Layer::Knobs => ("KNOBS", gfx::BLUE, "Y X B A choose KNOB1-4, up/down turn it, and the choice is kept. Left/right: ALGORITHM, L1/R1: MASTER. On the Pro the sticks turn the knobs directly."),
            Layer::Keys => ("KEYS", gfx::RED, "Where the four notes sit: left/right the root key, L1/R1 an octave, up/down the shape. START: the port menu (if MENU does nothing)."),
        };
        s.round(x0 + 24, 40, 720, 600, [26, 34, 36]);
        s.text(x0 + 56, 64, 4, color, title);
        // (u3) the text under the box: 40 columns from x 40 (to 680, well inside the LCD's 768
        // and clear of the box's edge), up to five lines
        for (i, line) in gfx::wrap(text, 40, 5).iter().enumerate() {
            s.text(x0 + 40, 648 + i as i32 * 23, 2, DIM, line);
        }
        // a label beside a control: large if it fits, else smaller (right-aligned to x if `right`)
        let side = |s: &mut Surf, x: i32, y: i32, right: bool, room: i32, c: gfx::Rgb, t: &str| {
            let n = t.chars().count() as i32;
            let (scale, t) = if n * 24 <= room { (3, t.to_string()) } else { (2, gfx::fit(t, (room / 16) as usize)) };
            let w = t.chars().count() as i32 * 8 * scale;
            s.text(if right { x - w } else { x }, y - 4 * scale, scale, c, &t);
        };
        // the shoulders
        let modifier = |pad: Pad| -> (String, gfx::Rgb) {
            if label_modifier_held(layer, pad) {
                return ("held".into(), AMBER);
            }
            match (layer, pad) {
                (Layer::Function, _) if self.prof.latch => ("+ latch".into(), DIM),
                (Layer::Play | Layer::Navigate, Pad::L2) => ("FUNCTION".into(), FG),
                (Layer::Play | Layer::Navigate, _) => ("KNOBS".into(), FG),
                (Layer::Knobs, _) => ("KEYS".into(), DIM),
                _ => (String::new(), DIM),
            }
        };
        for (i, (name, slot, pad)) in [("L2", None, Pad::L2), ("L1", Some(8), Pad::L1), ("R1", Some(9), Pad::R1), ("R2", None, Pad::R2)].into_iter().enumerate() {
            let x = x0 + 56 + i as i32 * 168;
            let held = label_modifier_held(layer, pad);
            s.round(x, 130, 128, 36, if held { AMBER } else { [52, 64, 66] });
            center(s, x + 64, 140, 2, if held { [0, 0, 0] } else { DIM }, name);
            let (text, c) = match slot {
                Some(sl) => label(sl),
                None => modifier(pad),
            };
            center(s, x + 64, 178, 3, c, &text);
        }
        // the D-pad
        let (cx, cy) = (x0 + 210, 380);
        s.rect(cx - 20, cy - 55, 40, 110, [52, 64, 66]);
        s.rect(cx - 55, cy - 20, 110, 40, [52, 64, 66]);
        let (t, c) = label(0);
        center(s, cx, cy - 55 - 34, 3, c, &t);
        let (t, c) = label(1);
        center(s, cx, cy + 55 + 10, 3, c, &t);
        let (t, c) = label(2);
        side(s, cx - 65, cy, true, 110, c, &t);
        let (t, c) = label(3);
        side(s, cx + 65, cy, false, 105, c, &t);
        // the face buttons (Y left, X top, A right, B bottom)
        let (fx, fy) = (x0 + 570, 380);
        for (slot, name, dx, dy) in [(7, "Y", -48, 0), (6, "X", 0, -48), (4, "A", 48, 0), (5, "B", 0, 48)] {
            s.disc(fx + dx, fy + dy, 22, [52, 64, 66]);
            s.text(fx + dx - 8, fy + dy - 8, 2, DIM, name);
            let (t, c) = label(slot);
            match name {
                "X" => center(s, fx, fy - 48 - 22 - 34, 3, c, &t),
                "B" => center(s, fx, fy + 48 + 22 + 8, 3, c, &t),
                "Y" => side(s, fx - 80, fy, true, 100, c, &t),
                _ => side(s, fx + 80, fy, false, 94, c, &t),
            }
        }
        // SELECT, MENU, START
        for (i, (name, slot)) in [("select", Some(11)), ("menu", None), ("start", Some(10))].into_iter().enumerate() {
            let x = x0 + 300 + i as i32 * 84;
            center(s, x + 28, 498, 1, DIM, name);
            s.round(x, 512, 56, 18, [52, 64, 66]);
            let (t, c) = match slot {
                Some(sl) if layer == Layer::Keys && sl == 10 => ("menu".to_string(), FG),
                Some(sl) => label(sl),
                None => ("menu".into(), DIM),
            };
            center(s, x + 28, 540, 2, c, &t);
        }
        // the Pro's sticks and L3/R3, F1/F2
        let mut extra = Vec::new();
        if PRO.load(Ordering::Relaxed) {
            let st = |v: usize, h: usize| format!("{} ^v  {} <>", label(v).0, label(h).0);
            extra.push(format!("left stick  {}   L3 {}", st(STICK0, STICK0 + 1), label(12).0));
            extra.push(format!("right stick {}   R3 {}", st(STICK0 + 2, STICK0 + 3), label(13).0));
        }
        if evin::KEYS.load(Ordering::Relaxed) {
            extra.push(format!("F1 {}   F2 {}", label(14).0, label(15).0));
        }
        for (i, line) in extra.iter().enumerate() {
            s.text(x0 + 56, 572 + i as i32 * 20, 2, FG, &gfx::fit(line, 42));
        }
    }

    /// (u1) The big overlay over the LCD: the layer held, drawn as the Brick.
    fn draw_overlay(&self, s: &mut Surf) {
        s.clear([18, 24, 26]);
        self.diagram(s, 0, self.layer());
    }

    /// (u1) The port menu, the help, or the editor, over the whole screen.
    fn draw_screen(&self, s: &mut Surf) {
        use gfx::{AMBER, DIM, FG, GREEN, SEL};
        match self.screen {
            Screen::Edit(_) => self.draw_editor(s),
            Screen::Help(l) => {
                s.clear([12, 18, 20]);
                self.diagram(s, 0, LAYERS[l]);
                // the layers at the right
                let x = LCD_PX as i32 + 8;
                s.text(x, 24, 2, GREEN, "WHAT THE");
                s.text(x, 46, 2, GREEN, "BUTTONS DO");
                for (i, name) in LAYER_TITLES.iter().enumerate() {
                    let y = 100 + i as i32 * 40;
                    if i == l {
                        s.rect(LCD_PX as i32, y - 8, SIDE_W as i32, 34, SEL);
                    }
                    s.text(x, y, 2, if i == l { FG } else { DIM }, name);
                }
                for (i, line) in ["< > or L1/R1:", "another layer", "", "Y customize", "B back", "MENU close"].iter().enumerate() {
                    s.text(x, 340 + i as i32 * 22, 2, DIM, line);
                }
            }
            _ => {
                s.clear([12, 18, 20]);
                let sel = if let Screen::Menu(sel) = self.screen { sel } else { 0 };
                s.text(48, 40, 4, GREEN, "FM-1");
                s.text(48 + 5 * 32, 52, 2, DIM, &gfx::fit(&self.file.firmware, 40));
                let slider = evin::slider_navigate().is_some();
                let rows = [
                    "Help: what the buttons do".to_string(),
                    "Customize buttons".into(),
                    format!("Mode: {}", if self.navigate { "NAVIGATE (A enter, B back)" } else { "PLAY (face buttons play notes)" }),
                    format!("Screen: {}", if self.panel { "PANEL (the FM-1's controls around the LCD)" } else { "BIG LCD (controls on the buttons)" }),
                    "Back to the firmwares (saves first)".into(),
                    "Quit FM-1 (saves first)".into(),
                    "Close".into(),
                ];
                for (i, row) in rows.iter().enumerate() {
                    let y = 130 + i as i32 * 56;
                    if i == sel {
                        s.round(32, y - 12, 960, 48, SEL);
                    }
                    s.text(56, y, 3, if i == sel { FG } else { DIM }, row);
                }
                let notes = [
                    "up/down choose, A take it, B or MENU close".to_string(),
                    "F1 goes back to the firmwares at any time (the save is written first).".into(),
                    "If MENU does nothing on your device: hold L2 and R2 and press START.".into(),
                    if slider { "The slider sets PLAY or NAVIGATE; this row changes it until it moves.".into() } else { "Mode: NAVIGATE turns the face buttons into the firmware's menu keys.".into() },
                ];
                let mut y = 500;
                for (i, note) in notes.iter().enumerate() {
                    for line in gfx::wrap(note, 60, 2) {
                        s.text(48, y, 2, if i == 0 { FG } else { DIM }, &line);
                        y += 24;
                    }
                    y += 6;
                }
                if self.prof.map != Profile::default_map() {
                    s.text(48, 700, 2, AMBER, "This firmware has its own layout (Customize buttons shows it).");
                }
            }
        }
    }

    /// The editor, over the whole screen.
    fn draw_editor(&self, s: &mut Surf) {
        use gfx::{AMBER, DIM, FG, GREEN, SEL};
        s.clear([10, 16, 18]);
        s.text(24, 12, 3, GREEN, "CUSTOMIZE BUTTONS");
        s.text(24 + 18 * 24, 18, 2, DIM, &gfx::fit(&format!("for {}", self.file.firmware), 34));
        let def = Profile::default_map();
        let edit = if let Screen::Edit(e) = self.screen { e } else { Edit::Menu(0) };
        match edit {
            Edit::Choose { layer, slot, sel, top } => {
                s.text(24, 52, 3, AMBER, &gfx::fit(&format!("{} in {}", SLOT_KEYS[slot], LAYER_TITLES[layer]), 40));
                let choices = bind_choices(slot >= STICK0);
                const GROUPS: [&str; 8] = ["", "buttons", "four notes", "encoders, pot", "knob focus", "the port", "the notes' place", "a fixed key"];
                for (row, i) in (top..choices.len()).take(CHOOSE_ROWS).enumerate() {
                    let y = 96 + row as i32 * 26;
                    let (group, bind) = choices[i];
                    if i == sel {
                        s.rect(16, y - 4, SCREEN_W as i32 - 32, 24, SEL);
                    }
                    let mark = if def[layer][slot] == bind { "  (default)" } else if self.prof.map[layer][slot] == bind { "  (now)" } else { "" };
                    s.text(32, y, 2, if i == sel { FG } else { DIM }, &gfx::fit(&format!("{}{mark}", self.describe(bind)), 40));
                    s.text(700, y, 2, DIM, GROUPS[group as usize]);
                }
            }
            _ => {
                let menu_sel = if let Edit::Menu(sel) = edit { Some(sel) } else { None };
                for (i, row) in EDIT_ROWS.iter().enumerate() {
                    let y = 52 + i as i32 * 26;
                    if menu_sel == Some(i) {
                        s.rect(16, y - 4, 700, 24, SEL);
                    }
                    let value = match i {
                        1 => format!(": {}  (< >)", if self.edit_nav { "NAVIGATE" } else { "PLAY" }),
                        2 => format!(": {} ms  (< >)", self.prof.presets_ms),
                        3 => format!(": {}  (A)", if self.prof.latch { "yes" } else { "no" }),
                        4 => format!(": {} %  (< >)", self.prof.deadzone),
                        5 => format!(": {} {}  (A: the current)", key_name(self.prof.root), SHAPES[self.prof.shape].0),
                        _ => String::new(),
                    };
                    s.text(32, y, 2, if menu_sel == Some(i) { FG } else { DIM }, &format!("{row}{value}"));
                }
                if edit == Edit::ConfirmReset {
                    s.text(600, 52 + 6 * 26, 2, AMBER, "A: reset  B: keep");
                }
                if edit == Edit::Capture {
                    s.rect(16, 48, 700, 24, AMBER);
                    s.text(32, 52, 2, [0, 0, 0], "PRESS THE BUTTON TO CHANGE");
                }
                // the layout: a column per layer, changed ones in amber
                let held = self.layer_for(self.edit_nav) as usize;
                let y0 = 268;
                let slots: Vec<usize> = (0..NSLOTS).filter(|&i| slot_shown(i)).collect();
                for (l, title) in LAYER_NAMES.iter().enumerate() {
                    let x = 8 + l as i32 * 203;
                    if edit == Edit::Capture && l == held {
                        s.rect(x - 4, y0 - 6, 202, 28 + slots.len() as i32 * 20, SEL);
                    }
                    s.text(x, y0, 2, GREEN, &gfx::fit(title, 12));
                    for (row, &i) in slots.iter().enumerate() {
                        let b = self.prof.map[l][i];
                        let fixed = LAYERS[l] == Layer::Keys && i == 10;
                        let color = if fixed { DIM } else if b != def[l][i] { AMBER } else { FG };
                        let text = if fixed { "menu".to_string() } else { b.short() };
                        s.text(x, y0 + 24 + row as i32 * 20, 2, color, &gfx::fit(&format!("{:<2} {text}", SLOT_SHORT[i]), 12));
                    }
                }
                let y = y0 + 30 + slots.len() as i32 * 20;
                s.text(8, y, 1, DIM, "L2, R2 and MENU are fixed; so is L2+R2+START (port menu). Labels (\"KNOB1 = Cutoff\"): the [labels] part of the file.");
            }
        }
        for (i, line) in gfx::wrap(&self.edit_note, 62, 1).iter().enumerate() {
            s.text(16, 722 + 20 * i as i32, 2, AMBER, line);
        }
        let keys = match edit {
            Edit::Choose { .. } => "up/down  < > group  L1/R1 page  A take  B back",
            Edit::Capture => "press a button or push a stick  MENU back",
            Edit::ConfirmReset => "A reset  B keep",
            _ => "up/down  A or < > change  B done",
        };
        s.text(16, 746, 2, FG, keys);
    }
}

// ---- (p6) the panel: the FM-1's controls drawn around the LCD, worked with a highlight ----

/// Where the LCD is in panel view: 2x, at the top in the middle.
const PANEL_LCD: (i32, i32, u32) = (272, 12, 480);

/// A control on the panel.
#[derive(Clone, Copy, PartialEq, Debug)]
enum PCtl {
    /// an encoder (matrix encoder number)
    Enc(u8),
    /// the MASTER pot
    Pot,
    /// one of the 14 buttons (matrix id)
    Btn(u8),
    /// a note key, 0 = F3 .. 26 = G5
    Key(u8),
}

/// The panel's controls and where they are (x, y, w, h), laid out as on the FM-1: MASTER, SELECT,
/// PRESETS, ALGORITHM and OCT-/OCT+ left of the screen, KNOB1-4 and the 12 buttons right of it,
/// the 27 keys under it (black keys in the upper row).
fn panel_ctls() -> &'static [(PCtl, i32, i32, i32, i32)] {
    static CTLS: std::sync::OnceLock<Vec<(PCtl, i32, i32, i32, i32)>> = std::sync::OnceLock::new();
    CTLS.get_or_init(|| {
        let mut v = Vec::new();
        let r = 44;
        for (c, cx, cy) in [(PCtl::Pot, 72, 92), (PCtl::Enc(ENC_SELECT), 196, 92), (PCtl::Enc(ENC_PRESETS), 72, 236), (PCtl::Enc(1), 196, 236)] {
            v.push((c, cx - r, cy - r, 2 * r, 2 * r));
        }
        v.push((PCtl::Btn(0), 16, 330, 108, 52));
        v.push((PCtl::Btn(1), 140, 330, 108, 52));
        for k in 0..4 {
            let cx = 796 + k * 64;
            v.push((PCtl::Enc(2 + k as u8), cx - 28, 62, 56, 56));
        }
        let rows: [[u8; 4]; 3] = [[2, 3, 4, 5], [6, 7, 8, 9], [10, 11, 12, 13]];
        for (ri, row) in rows.iter().enumerate() {
            for (i, &id) in row.iter().enumerate() {
                v.push((PCtl::Btn(id), 768 + i as i32 * 64, 150 + ri as i32 * 76, 58, 62));
            }
        }
        // F3..G5: white keys F G A B C D E F G A B C D E F G, black keys over the gaps
        let whites = [0u8, 2, 4, 6, 7, 9, 11, 12, 14, 16, 18, 19, 21, 23, 24, 26];
        let (kw, gap, x0) = (59, 4, 8);
        for (i, &n) in whites.iter().enumerate() {
            v.push((PCtl::Key(n), x0 + i as i32 * (kw + gap), 606, kw, 96));
        }
        for (n, after) in [(1u8, 0), (3, 1), (5, 2), (8, 4), (10, 5), (13, 7), (15, 8), (17, 9), (20, 11), (22, 12), (25, 14)] {
            let cx = x0 + (after + 1) * (kw + gap) - gap / 2;
            v.push((PCtl::Key(n), cx - kw / 2, 512, kw, 86));
        }
        v
    })
}

impl PCtl {
    fn turns(self) -> bool {
        matches!(self, PCtl::Enc(_) | PCtl::Pot)
    }

    fn name(self) -> String {
        match self {
            PCtl::Enc(e) => ENC_NAMES[e as usize].to_string(),
            PCtl::Pot => "MASTER".into(),
            PCtl::Btn(id) => BUTTONS[id as usize].to_string(),
            PCtl::Key(k) => key_name(k),
        }
    }
}

impl Controls {
    /// D-pad, A, B, X and Y with nothing held, in panel view.
    fn panel_input(&mut self, pad: Pad, now: Instant, out: &mut Vec<Action>) {
        let (c, ..) = panel_ctls()[self.cur];
        self.dirty = true;
        match pad {
            Pad::Up | Pad::Down | Pad::Left | Pad::Right if self.grab && c.turns() => {
                let sign = if matches!(pad, Pad::Up | Pad::Right) { 1 } else { -1 };
                self.panel_turn(c, sign, out);
                self.prep = Some((pad, now + Duration::from_millis(320), 0));
            }
            Pad::Up | Pad::Down | Pad::Left | Pad::Right => {
                self.panel_move(pad);
                self.prep = Some((pad, now + Duration::from_millis(320), 0));
            }
            Pad::X | Pad::Y if c.turns() => {
                self.panel_turn(c, if pad == Pad::Y { 1 } else { -1 }, out);
                self.prep = Some((pad, now + Duration::from_millis(320), 0));
            }
            Pad::A => match c {
                PCtl::Enc(_) | PCtl::Pot => self.grab = !self.grab,
                PCtl::Btn(id) => {
                    if id == REC {
                        self.rec = !self.rec;
                    }
                    if self.latched & 1 << id != 0 {
                        // (pressed again: A takes the latch's hold over, letting go lets it up)
                        self.latched &= !(1 << id);
                        self.holds[pad as usize] = Some(id);
                    } else {
                        self.hold(pad, id, out);
                    }
                }
                PCtl::Key(k) => {
                    if self.kheld & 1 << k != 0 {
                        self.kheld &= !(1 << k);
                        self.holds[pad as usize] = Some(KEY0 + k);
                    } else {
                        self.hold(pad, KEY0 + k, out);
                    }
                }
            },
            Pad::B => match c {
                PCtl::Enc(_) | PCtl::Pot => self.grab = false,
                PCtl::Btn(id) if self.latched & 1 << id != 0 => {
                    self.latched &= !(1 << id);
                    self.release(id, out);
                }
                PCtl::Btn(id) => {
                    self.latched |= 1 << id;
                    self.press(id, out);
                    eprintln!("Controls: {} held (panel)", BUTTONS[id as usize]);
                }
                PCtl::Key(k) if self.kheld & 1 << k != 0 => {
                    self.kheld &= !(1 << k);
                    self.release(KEY0 + k, out);
                }
                PCtl::Key(k) => {
                    self.kheld |= 1 << k;
                    self.press(KEY0 + k, out);
                }
            },
            _ => {}
        }
    }

    fn panel_turn(&mut self, c: PCtl, sign: i8, out: &mut Vec<Action>) {
        match c {
            PCtl::Enc(e) => self.turn(e, sign as i32, out),
            PCtl::Pot => self.step(Bind::Master(1), sign, out),
            _ => {}
        }
        self.dirty = true;
    }

    /// The highlight to the nearest control in the D-pad's direction (one more nearly straight
    /// on counts for more than one nearer).
    fn panel_move(&mut self, pad: Pad) {
        let ctls = panel_ctls();
        let centre = |i: usize| {
            let (_, x, y, w, h) = ctls[i];
            (x + w / 2, y + h / 2)
        };
        let (cx, cy) = centre(self.cur);
        let best = (0..ctls.len())
            .filter(|&i| i != self.cur)
            .filter_map(|i| {
                let (x, y) = centre(i);
                let (along, across) = match pad {
                    Pad::Up => (cy - y, x - cx),
                    Pad::Down => (y - cy, x - cx),
                    Pad::Left => (cx - x, y - cy),
                    _ => (x - cx, y - cy),
                };
                (along > 8).then_some((i, along + 3 * across.abs()))
            })
            .min_by_key(|&(_, score)| score);
        if let Some((i, _)) = best {
            (self.cur, self.grab) = (i, false);
        }
    }

    /// A held panel move or turn repeats from 320 ms on (turns at the knobs' rates: `tick`).
    fn panel_tick(&mut self, now: Instant, out: &mut Vec<Action>) {
        let Some((pad, at, n)) = self.prep else { return };
        if now < at {
            return;
        }
        if self.held & bit(pad) == 0 || !self.panel || !matches!(self.layer(), Layer::Play | Layer::Navigate) {
            self.prep = None;
            return;
        }
        let (c, ..) = panel_ctls()[self.cur];
        let turning = c.turns() && (self.grab || matches!(pad, Pad::X | Pad::Y));
        if turning {
            let sign = if matches!(pad, Pad::Up | Pad::Right | Pad::Y) { 1 } else { -1 };
            self.panel_turn(c, sign, out);
        } else if matches!(pad, Pad::Up | Pad::Down | Pad::Left | Pad::Right) {
            self.panel_move(pad);
            self.dirty = true;
        } else {
            self.prep = None;
            return;
        }
        let gap = match (c, turning, n) {
            (PCtl::Enc(ENC_PRESETS), true, _) => self.prof.presets_ms,
            (_, true, 0..=4) => 100,
            (_, true, 5..=14) => 60,
            (_, true, _) => 33,
            _ => 160,
        };
        self.prep = Some((pad, now + Duration::from_millis(gap), n + 1));
    }

    /// The panel over the whole screen (the LCD is drawn into `PANEL_LCD` after it). Only what
    /// changed is drawn again: the parts that never change are kept in `pbase`, and a control or
    /// a line of words is drawn again when what it shows does. Returns the rectangle that
    /// changed, if any (x, y, w, h).
    fn draw_panel(&mut self, s: &mut Surf) -> Option<(i32, i32, i32, i32)> {
        let first = self.pbase.is_none() || self.psig.is_empty();
        if self.pbase.is_none() {
            self.pbase = Some(panel_base());
        }
        let n = panel_ctls().len();
        if first {
            if let Some(base) = &self.pbase {
                s.px.copy_from_slice(&base.px);
            }
            self.psig = vec![u64::MAX; n + 3];
        }
        let mut sigs = Vec::with_capacity(n + 3);
        for i in 0..n {
            sigs.push(self.ctl_sig(i));
        }
        let texts = self.panel_texts();
        for t in &texts {
            sigs.push(hash_of(&[t as &dyn std::fmt::Debug]));
        }
        let mut changed: Option<(i32, i32, i32, i32)> = None;
        let mut grow = |r: (i32, i32, i32, i32)| {
            changed = Some(match changed {
                None => r,
                Some((x, y, w, h)) => {
                    let (x0, y0) = (x.min(r.0), y.min(r.1));
                    let (x1, y1) = ((x + w).max(r.0 + r.2), (y + h).max(r.1 + r.3));
                    (x0, y0, x1 - x0, y1 - y0)
                }
            })
        };
        // (the first draw puts the whole base down, so all of it goes to the screen: the texture
        // starts empty)
        if first {
            grow((0, 0, SCREEN_W as i32, SCREEN_H as i32));
        }
        let Some(base) = self.pbase.take() else { return None };
        // a control's place with room for its highlight; places overlap, so a control next to
        // one put back to the base is drawn again too
        let place = |i: usize| {
            let (_, x, y, w, h) = panel_ctls()[i];
            (x - 12, y - 12, w + 24, h + 24)
        };
        let meets = |a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)| a.0 < b.0 + b.2 && b.0 < a.0 + a.2 && a.1 < b.1 + b.3 && b.1 < a.1 + a.3;
        let redo: Vec<usize> = (0..n).filter(|&i| sigs[i] != self.psig[i]).collect();
        for &i in &redo {
            restore(s, &base, place(i));
            grow(place(i));
        }
        for i in 0..n {
            if redo.contains(&i) || redo.iter().any(|&j| meets(place(i), place(j))) {
                self.draw_ctl(s, i);
            }
        }
        for (k, t) in texts.iter().enumerate() {
            if sigs[n + k] == self.psig[n + k] {
                continue;
            }
            let r = PANEL_TEXT[k];
            restore(s, &base, r);
            draw_texts(s, k, t);
            grow(r);
        }
        self.pbase = Some(base);
        self.psig = sigs;
        changed.map(|(x, y, w, h)| {
            let (x0, y0) = (x.max(0), y.max(0));
            let (x1, y1) = ((x + w).min(SCREEN_W as i32), (y + h).min(SCREEN_H as i32));
            (x0, y0, x1 - x0, y1 - y0)
        })
    }

    fn panel_held(&self) -> bool {
        !matches!(self.layer(), Layer::Play | Layer::Navigate)
    }

    /// What control `i` shows, as a number: it is drawn again when this changes.
    fn ctl_sig(&self, i: usize) -> u64 {
        let (c, ..) = panel_ctls()[i];
        let cur = i == self.cur && !self.panel_held();
        let state = match c {
            PCtl::Pot => (self.master as i64, 0),
            PCtl::Enc(e) => (self.sent[e as usize] as i64, if (2..=5).contains(&e) { self.turned[e as usize - 2].1.is_some() as i64 } else { 0 }),
            PCtl::Btn(id) => (self.down[id as usize] as i64, (self.latched >> id & 1) as i64 * 2 + (id == REC && self.rec) as i64),
            PCtl::Key(k) => (self.down[(KEY0 + k) as usize] as i64, (self.kheld >> k & 1) as i64),
        };
        hash_of(&[&cur, &(cur && self.grab), &state])
    }

    /// Control `i` as it is now.
    fn draw_ctl(&self, s: &mut Surf, i: usize) {
        use gfx::{AMBER, BLUE, FG, S16, S20};
        let (c, x, y, w, h) = panel_ctls()[i];
        let cur = i == self.cur && !self.panel_held();
        let (cx, cy) = (x + w / 2, y + h / 2);
        match c {
            PCtl::Enc(_) | PCtl::Pot => {
                let r = w / 2;
                if cur {
                    s.aring(cx as f32, cy as f32, r as f32 + 7.0, 4.0, if self.grab { AMBER } else { P_HI }, 255, 0, SCREEN_H as i32);
                }
                s.dot(cx as f32, cy as f32, r as f32, [22, 23, 26], 255);
                s.dot(cx as f32, cy as f32, r as f32 - 5.0, [58, 60, 66], 255);
                // the pointer: the pot by its value, an encoder by the clicks sent (24 a turn)
                let a = match c {
                    PCtl::Pot => (self.master as f32 / 1023.0 - 0.5) * 1.5 * std::f32::consts::PI,
                    PCtl::Enc(e) => self.sent[e as usize] as f32 * std::f32::consts::PI / 12.0,
                    _ => 0.0,
                };
                let lit = matches!(c, PCtl::Enc(e @ 2..=5) if self.turned[e as usize - 2].1.is_some());
                let tip = if lit { BLUE } else { FG };
                for t in 0..((r - 10) / 2) {
                    let d = (r - 8 - 2 * t) as f32;
                    s.dot(cx as f32 + d * a.sin(), cy as f32 - d * a.cos(), 2.5, tip, 255);
                }
            }
            PCtl::Btn(id) => {
                let latched = self.latched & 1 << id != 0;
                let down = self.down[id as usize] > 0;
                if cur {
                    s.rrect(x - 5, y - 5, w + 10, h + 10, 12, P_HI, 255);
                }
                let fill = if latched { AMBER } else if down { P_DOWN } else if id == REC && self.rec { [190, 70, 60] } else { P_CAP };
                s.rrect(x, y, w, h, 9, fill, 255);
                let ink = if latched || down { [10, 10, 10] } else { P_SILK };
                let size = if gfx::tw(S20, BUTTONS[id as usize]) <= w - 6 { S20 } else { S16 };
                let t = BUTTONS[id as usize];
                s.txt(cx - gfx::tw(size, t) / 2, cy - gfx::line_h(size) / 2, size, ink, t);
            }
            PCtl::Key(k) => {
                let id = KEY0 + k;
                let latched = self.kheld & 1 << k != 0;
                let down = self.down[id as usize] > 0;
                if cur {
                    s.rrect(x - 4, y - 4, w + 8, h + 8, 14, P_HI, 255);
                }
                let fill = if latched { AMBER } else if down { P_DOWN } else { P_KEY };
                s.rrect(x, y, w, h, 12, fill, 255);
                if (k + 53) % 12 == 0 {
                    let ink = if latched || down { [10, 10, 10] } else { P_SILK };
                    let t = key_name(k);
                    s.txt(cx - gfx::tw(S16, &t) / 2, y + h - 26, S16, ink, &t);
                }
            }
        }
    }

    /// The words on the panel: under the left knobs (what is highlighted), under the buttons
    /// (what the face buttons do with it), and the bottom line.
    fn panel_texts(&self) -> [Vec<(String, gfx::Rgb)>; 3] {
        use gfx::{AMBER, BLUE, DIM, FG, GREEN, S16};
        let (c, ..) = panel_ctls()[self.cur];
        let held = self.panel_held();
        let left = if held {
            vec![(LAYER_NAMES[self.layer() as usize].to_string(), AMBER), ("layer held".into(), DIM)]
        } else if self.grab {
            vec![(c.name(), FG), ("grabbed: D-pad turns".into(), AMBER)]
        } else {
            vec![(c.name(), FG), (gfx::fit_px(S16, &self.file.firmware, 236), DIM)]
        };
        let mut right: Vec<(String, gfx::Rgb)> = if held {
            vec![("Let go of L2/R2".into(), DIM), ("for the panel".into(), DIM)]
        } else if c.turns() {
            vec![("X/Y turn   A grab".into(), DIM), ("D-pad move   B let go".into(), DIM)]
        } else {
            vec![("A press   B hold down".into(), DIM), ("D-pad move".into(), DIM)]
        };
        let stuck = self.latched.count_ones() + self.kheld.count_ones();
        if stuck > 0 {
            right.push((format!("{stuck} held down (tap L2: let go)"), AMBER));
        }
        let bottom = vec![(
            "D-pad move   A press   B hold down   X/Y turn   L1/R1 OCT   L2/R2 layers   MENU menu".to_string(),
            if self.navigate { BLUE } else { GREEN },
        )];
        [left, right, bottom]
    }
}

const P_HI: gfx::Rgb = [90, 210, 240];
const P_DOWN: gfx::Rgb = [120, 200, 150];
const P_CAP: gfx::Rgb = [66, 69, 75];
const P_SILK: gfx::Rgb = [200, 198, 190];
const P_KEY: gfx::Rgb = [104, 84, 88];

/// Where the panel's words go (x, y, w, h): `Controls::panel_texts`.
const PANEL_TEXT: [(i32, i32, i32, i32); 3] = [(8, 402, 250, 64), (762, 394, 258, 96), (0, 722, 1024, 40)];

fn draw_texts(s: &mut Surf, k: usize, lines: &[(String, gfx::Rgb)]) {
    use gfx::{S16, S20};
    let (x, y, w, _) = PANEL_TEXT[k];
    for (i, (t, c)) in lines.iter().enumerate() {
        match k {
            0 => {
                s.txt(x + 8, y + 6 + i as i32 * 28, S20, *c, t);
            }
            1 => {
                s.txt(x + 6, y + 6 + i as i32 * 26, S16, *c, t);
            }
            _ => {
                s.txt(x + (w - gfx::tw(S16, t)) / 2, y + 8, S16, *c, t);
            }
        }
    }
}

/// The parts of the panel that never change: the body, the trays, the LCD's bezel, the labels.
fn panel_base() -> Surf {
    use gfx::S16;
    let mut s = Surf::new(SCREEN_W as usize, SCREEN_H as usize);
    s.clear([40, 42, 46]);
    let (lx, ly, lw) = PANEL_LCD;
    let tray = [26, 27, 30];
    s.rrect(lx - 10, ly - 8, lw as i32 + 20, lw as i32 + 16, 14, [10, 10, 12], 255);
    s.rrect(8, 316, 248, 80, 14, tray, 255);
    s.rrect(758, 140, 260, 236, 14, tray, 255);
    s.rrect(2, 504, 1020, 206, 16, tray, 255);
    for &(c, x, y, w, _) in panel_ctls() {
        if c.turns() {
            let label = match c {
                PCtl::Enc(e @ 2..=5) => format!("KNOB{}", e - 1),
                _ => c.name(),
            };
            s.txt(x + w / 2 - gfx::tw(S16, &label) / 2, y - 24, S16, P_SILK, &label);
        }
    }
    s
}

/// The rectangle `r` of `s` as it is in `base`.
fn restore(s: &mut Surf, base: &Surf, r: (i32, i32, i32, i32)) {
    let (x0, x1) = (r.0.clamp(0, s.w as i32) as usize, (r.0 + r.2).clamp(0, s.w as i32) as usize);
    let (y0, y1) = (r.1.clamp(0, s.h as i32) as usize, (r.1 + r.3).clamp(0, s.h as i32) as usize);
    for row in y0..y1 {
        let (a, b) = ((row * s.w + x0) * 4, (row * s.w + x1) * 4);
        s.px[a..b].copy_from_slice(&base.px[a..b]);
    }
}

/// (u1) A modifier is held in that layer (drawn lit).
fn label_modifier_held(layer: Layer, pad: Pad) -> bool {
    matches!((layer, pad), (Layer::Function, Pad::L2) | (Layer::Knobs, Pad::R2) | (Layer::Keys, Pad::L2 | Pad::R2))
}

/// (u1) A small picture of where a control is on the Brick (28 x 28): the D-pad with an arm or
/// two lit, the face buttons with one or more lit, the shoulders (L2 R2 above L1 R1), the three
/// small buttons (SELECT MENU START), a stick (its axis, or its click), F1/F2.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Pict {
    /// 1 up, 2 down, 4 left, 8 right
    Dpad(u8),
    /// 1 Y, 2 X, 4 A, 8 B
    Face(u8),
    /// 1 L1, 2 R1, 4 L2, 8 R2
    Shoulder(u8),
    /// 1 SELECT, 2 MENU, 4 START
    Small(u8),
    /// which (0 left, 1 right), what (0 vertical, 1 horizontal, 2 click)
    Stick(u8, u8),
    /// 1 F1, 2 F2
    Fkey(u8),
}

impl Pict {
    /// The picture for these slots (all of one kind).
    fn of(slots: &[usize]) -> Pict {
        let mask = |f: &dyn Fn(usize) -> u8| slots.iter().fold(0, |m, &s| m | f(s));
        match slots.first().copied().unwrap_or(0) {
            0..=3 => Pict::Dpad(mask(&|s| 1 << s)),
            4..=7 => Pict::Face(mask(&|s| match s {
                7 => 1,
                6 => 2,
                4 => 4,
                _ => 8,
            })),
            8 | 9 => Pict::Shoulder(mask(&|s| 1 << (s - 8))),
            10 => Pict::Small(4),
            11 => Pict::Small(1),
            12 | 13 => Pict::Stick(slots[0] as u8 - 12, 2),
            14 | 15 => Pict::Fkey(mask(&|s| 1 << (s - 14))),
            s => Pict::Stick(((s - STICK0) / 2) as u8, ((s - STICK0) % 2) as u8),
        }
    }

    fn draw(self, s: &mut Surf, x: i32, y: i32, on: gfx::Rgb) {
        let off = [58, 72, 74];
        let c = |lit: bool| if lit { on } else { off };
        match self {
            Pict::Dpad(m) => {
                s.rect(x + 10, y, 8, 28, off);
                s.rect(x, y + 10, 28, 8, off);
                if m & 1 != 0 {
                    s.rect(x + 10, y, 8, 11, on);
                }
                if m & 2 != 0 {
                    s.rect(x + 10, y + 17, 8, 11, on);
                }
                if m & 4 != 0 {
                    s.rect(x, y + 10, 11, 8, on);
                }
                if m & 8 != 0 {
                    s.rect(x + 17, y + 10, 11, 8, on);
                }
            }
            Pict::Face(m) => {
                s.disc(x + 5, y + 14, 5, c(m & 1 != 0));
                s.disc(x + 14, y + 5, 5, c(m & 2 != 0));
                s.disc(x + 23, y + 14, 5, c(m & 4 != 0));
                s.disc(x + 14, y + 23, 5, c(m & 8 != 0));
            }
            Pict::Shoulder(m) => {
                s.round(x, y + 3, 12, 9, c(m & 4 != 0));
                s.round(x + 16, y + 3, 12, 9, c(m & 8 != 0));
                s.round(x, y + 16, 12, 9, c(m & 1 != 0));
                s.round(x + 16, y + 16, 12, 9, c(m & 2 != 0));
            }
            Pict::Small(m) => {
                for (i, b) in [1, 2, 4].into_iter().enumerate() {
                    s.round(x + i as i32 * 10, y + 11, 8, 6, c(m & b != 0));
                }
            }
            Pict::Stick(_, what) => {
                s.ring(x + 14, y + 14, 13, 2, on);
                match what {
                    0 => s.rect(x + 13, y + 5, 3, 18, on),
                    1 => s.rect(x + 5, y + 13, 18, 3, on),
                    _ => s.disc(x + 14, y + 14, 6, on),
                }
            }
            Pict::Fkey(m) => {
                s.round(x, y + 8, 12, 12, c(m & 1 != 0));
                s.round(x + 16, y + 8, 12, 12, c(m & 2 != 0));
            }
        }
    }
}

/// The SDL thread while a firmware runs: input to the emulator, its LCD frames to the screen (the
/// emulator thread queues its samples itself). True: quit.
fn run_live(
    shared: &Shared,
    commands: &mpsc::Sender<Cmd>,
    audio: &sdl2::AudioSubsystem,
    canvas: &mut WindowCanvas,
    events: &mut sdl2::EventPump,
    padin: &mut PadIn,
    profile: ProfileFile,
) -> Result<bool, String> {
    eprintln!("Opening audio via {}", audio.current_audio_driver());
    // FM1_AUDIO_SAMPLES: the device buffer in frames (default 1024, PipeWire's quantum here: at
    // 512 the audio path's wakeups cost the emulator thread 3-4% on the Brick, section 6 of
    // docs/changes-from-upstream.md; 512 is ~12 ms less latency)
    let frames = std::env::var("FM1_AUDIO_SAMPLES").ok().and_then(|v| v.parse::<u16>().ok()).filter(|&n| (64..=8192).contains(&n)).unwrap_or(1024);
    // SAFETY: SDL's audio subsystem is up (`audio`); a queue-mode device (no callback), paused
    // until the emulator thread has queued its lead
    let dev = unsafe {
        let mut want: sdl2::sys::SDL_AudioSpec = std::mem::zeroed();
        (want.freq, want.format, want.channels, want.samples) = (44_100, 0x8010, 2, frames); // AUDIO_S16LSB
        let mut got: sdl2::sys::SDL_AudioSpec = std::mem::zeroed();
        let dev = sdl2::sys::SDL_OpenAudioDevice(std::ptr::null(), 0, &want, &mut got, 0);
        if dev == 0 {
            eprintln!("Audio unavailable: {}. Continuing with display and controls.", sdl2::get_error());
        } else {
            eprintln!("Audio opened: AudioSpec {{ freq: {}, format: {:#x}, channels: {}, samples: {}, size: {} }}", got.freq, got.format, got.channels, got.samples, got.size);
        }
        dev
    };
    shared.audio_dev.store(if dev == 0 { u32::MAX } else { dev }, Ordering::Relaxed);
    eprintln!("Creating LCD texture");
    let creator = canvas.texture_creator();
    let mut display = creator
        .create_texture_streaming(PixelFormatEnum::RGBA32, LCD, LCD)
        .map_err(|error| error.to_string())?;
    let mut pixels = vec![0; (LCD * LCD * 4) as usize];
    let mut fb_copy: Vec<u16> = Vec::new();
    // (deep8) the column right of the LCD is a texture: made when a layer or a selection in it
    // changes, and only copied for a frame. (u1) The overlay (over the LCD) and the port menu,
    // help and editor (over everything) are drawn into textures of their own, made when first
    // asked for and drawn again when they change.
    let mut ctl = Controls::new(profile);
    let mut side = Surf::new(SIDE_W as usize, SCREEN_H as usize);
    let mut side_tex = creator
        .create_texture_streaming(PixelFormatEnum::RGBA32, SIDE_W, SCREEN_H)
        .map_err(|error| error.to_string())?;
    let mut over: Option<(Surf, Texture)> = None;
    let mut full: Option<(Surf, Texture)> = None;
    // (p6) the panel, over the whole screen with the LCD drawn into it
    let mut panel: Option<(Surf, Texture)> = None;
    let (mut side_draws, mut side_time) = (0u32, Duration::ZERO);
    let mut actions: Vec<Action> = Vec::new();
    eprintln!(
        "Controls: {}; {}",
        if ctl.classic { "classic (FM1_CONTROLS=classic)" } else { "layers (L2 function, R2 knobs, L2+R2 keys, MENU port menu)" },
        if ctl.navigate { "NAVIGATE" } else { "PLAY" }
    );
    // (an F1 or the slider while the picker was shown is not this firmware's)
    let _ = evin::drain();
    let _leds = leds::Session;
    let start = Instant::now();
    let mut next_frame = start;
    let mut first_frame = true;
    let mut shown = 0u64;
    // FM1_FPS: the most LCD frames drawn a second (default 30)
    let frame_interval = Duration::from_micros(1_000_000 / std::env::var("FM1_FPS").ok().and_then(|v| v.parse::<u64>().ok()).filter(|&f| (1..=60).contains(&f)).unwrap_or(30));
    let mut report_start = start;
    let mut drawing_time = Duration::ZERO;
    let mut frames = 0;
    let mut drains_seen = 0u64;

    let run_secs = std::env::var("FM1_RUN_SECS").ok().and_then(|v| v.parse::<u64>().ok());
    let back_secs = std::env::var("FM1_TEST_BACK_SECS").ok().and_then(|v| v.parse::<u64>().ok());
    // (testing: FM1_NO_LCD=1 draws no LCD frames)
    let no_lcd = std::env::var_os("FM1_NO_LCD").is_some_and(|v| v != "0");
    // (testing: FM1_LCD_TEST=copy takes the frames and draws nothing; =present draws the last
    // frame 30 times a second without taking any)
    // FM1_SDL_SLEEP_US: this loop's sleep, default 4000 (deep8; it was 1000: 830 wake-ups a
    // second, each a pass through SDL's event pump, cost the emulator thread ~1%)
    let lcd_test = std::env::var("FM1_LCD_TEST").unwrap_or_default();
    let loop_sleep = Duration::from_micros(std::env::var("FM1_SDL_SLEEP_US").ok().and_then(|v| v.parse::<u64>().ok()).filter(|&us| (100..=20_000).contains(&us)).unwrap_or(4000));
    let mut rows_taken = 0usize;
    *shared.lcd.lock().map_err(|_| "LCD lock")? = (0, Vec::new(), (LCD as usize, 0));
    let _live = Live::enter();
    let _midi = midi::Attach::to(commands);
    loop {
        if shared.stop.load(Ordering::Relaxed) {
            eprintln!("Emulator stopped");
            return Ok(false);
        }
        if run_secs.is_some_and(|secs| start.elapsed() >= Duration::from_secs(secs)) {
            return Ok(true);
        }
        if back_secs.is_some_and(|secs| start.elapsed() >= Duration::from_secs(secs)) {
            eprintln!("Returning to picker");
            return Ok(false);
        }
        let now = Instant::now();
        for event in events.poll_iter() {
            if matches!(event, Event::Quit { .. }) {
                eprintln!("Live view received SDL quit");
                return Ok(true);
            }
            if let Some((pad, down)) = padin.read(&event) {
                ctl.event(pad, down, now, &mut actions);
            }
        }
        // (u1) F1, F2 and the slider (evdev)
        for ext in evin::drain() {
            match ext {
                evin::Ext::Key(pad, down) => ctl.event(pad, down, now, &mut actions),
                evin::Ext::Slider(v) => ctl.set_mode(v != evin::conf().slider_play, "the slider"),
            }
        }
        ctl.tick(now, padin.axes, &mut actions);
        for action in actions.drain(..) {
            let _ = commands.send(Cmd::Action(action));
        }
        if let Some(quit) = ctl.leave.take() {
            eprintln!("{}", if quit { "Quit from the port menu" } else { "Returning to picker" });
            return Ok(quit);
        }
        // (u1) F2's LED amber while something is latched, F1's blinking red while REC is on;
        // (u3) the back and shoulders: the layer held (dimmed, in the hub's colours as the LEDs show them), red with
        // REC; the stick rings: a knob that turns, and in KNOBS the chosen one's, faintly
        let blink = ctl.rec && start.elapsed().as_millis() / 250 % 2 == 0;
        let layer = match ctl.layer() {
            _ if ctl.rec => if blink { leds::dim([255, 0, 0], 0.5) } else { [0; 3] },
            Layer::Function => leds::dim(leds::AMBER, 0.35),
            Layer::Knobs => leds::dim(leds::CYAN, 0.35),
            Layer::Keys => leds::dim(leds::PINK, 0.35),
            Layer::Play | Layer::Navigate => [0; 3],
        };
        let chosen = (ctl.layer() == Layer::Knobs).then(|| KNOBS[ctl.knob].1).flatten().filter(|e| (2..=5).contains(e)).map(|e| (e as usize - 2) / 2);
        let rings = [0, 1].map(|r| {
            let turned = leds::fade(ctl.lit[2 * r], now).max(leds::fade(ctl.lit[2 * r + 1], now));
            let base = if chosen == Some(r) { 0.15 } else { 0.0 };
            leds::dim(leds::CYAN, (turned * 0.6).max(base))
        });
        leds::show(leds::Frame { f1: if blink { [255, 0, 0] } else { [0; 3] }, f2: if ctl.latched != 0 { leds::AMBER } else { [0; 3] }, layer, rings });
        // the column, the overlay or what is over the screen again, if a layer or a selection
        // changed
        let mut redraw = false;
        if std::mem::take(&mut ctl.dirty) {
            let at = Instant::now();
            if ctl.screen != Screen::Live {
                if full.is_none() {
                    let surf = Surf::new(SCREEN_W as usize, SCREEN_H as usize);
                    let tex = creator.create_texture_streaming(PixelFormatEnum::RGBA32, SCREEN_W, SCREEN_H).map_err(|error| error.to_string())?;
                    full = Some((surf, tex));
                }
                if let Some((surf, tex)) = full.as_mut() {
                    ctl.draw_screen(surf);
                    tex.update(None, &surf.px, SCREEN_W as usize * 4).map_err(|error| error.to_string())?;
                }
            } else {
                if ctl.panel {
                    if panel.is_none() {
                        let surf = Surf::new(SCREEN_W as usize, SCREEN_H as usize);
                        let tex = creator.create_texture_streaming(PixelFormatEnum::RGBA32, SCREEN_W, SCREEN_H).map_err(|error| error.to_string())?;
                        panel = Some((surf, tex));
                        // (a new texture is empty: the next draw is a whole one)
                        ctl.psig.clear();
                    }
                    if let Some((surf, tex)) = panel.as_mut() {
                        if let Some((x, y, w, h)) = ctl.draw_panel(surf).filter(|r| r.2 > 0 && r.3 > 0) {
                            let at = (y as usize * SCREEN_W as usize + x as usize) * 4;
                            tex.update(Rect::new(x, y, w as u32, h as u32), &surf.px[at..], SCREEN_W as usize * 4).map_err(|error| error.to_string())?;
                        }
                    }
                } else {
                    ctl.draw_side(&mut side);
                    side_tex.update(None, &side.px, SIDE_W as usize * 4).map_err(|error| error.to_string())?;
                }
                if ctl.overlay {
                    if over.is_none() {
                        let surf = Surf::new(LCD_PX as usize, SCREEN_H as usize);
                        let tex = creator.create_texture_streaming(PixelFormatEnum::RGBA32, LCD_PX, SCREEN_H).map_err(|error| error.to_string())?;
                        over = Some((surf, tex));
                    }
                    if let Some((surf, tex)) = over.as_mut() {
                        ctl.draw_overlay(surf);
                        tex.update(None, &surf.px, LCD_PX as usize * 4).map_err(|error| error.to_string())?;
                    }
                }
            }
            (side_draws, side_time) = (side_draws + 1, side_time + at.elapsed());
            redraw = true;
        }

        let mut frame = None;
        if now >= next_frame && !no_lcd {
            shared.want_frame.store(true, Ordering::Relaxed);
            // (deep6: copy under the lock, convert after it: the emulator thread waits on this lock)
            let w = LCD as usize;
            let mut copied = shared.lcd.lock().ok().filter(|lcd| lcd.0 != shown).map(|mut lcd| {
                let (lo, hi) = std::mem::replace(&mut lcd.2, (w, 0));
                if fb_copy.len() != lcd.1.len() {
                    fb_copy.clone_from(&lcd.1);
                    (lcd.0, 0, w)
                } else {
                    if lo < hi {
                        fb_copy[lo * w..hi * w].copy_from_slice(&lcd.1[lo * w..hi * w]);
                    }
                    (lcd.0, lo, hi.max(lo))
                }
            });
            if lcd_test == "present" && fb_copy.len() == w * w {
                copied = Some((shown + 1, 0, w));
            } else if lcd_test == "present" {
                fb_copy = vec![0; w * w];
            }
            if lcd_test == "copy" {
                if let Some((no, lo, hi)) = copied.take() {
                    (shown, next_frame) = (no, now + frame_interval);
                    rows_taken += hi - lo;
                    frames += 1;
                }
            }
            frame = copied.map(|(no, lo, hi)| {
                rows_taken += hi - lo;
                for (dst, &src) in pixels[lo * w * 4..hi * w * 4].chunks_exact_mut(4).zip(&fb_copy[lo * w..hi * w]) {
                    let red = (src >> 11) as u8;
                    let green = ((src >> 5) & 63) as u8;
                    let blue = (src & 31) as u8;
                    dst.copy_from_slice(&[
                        (red << 3) | (red >> 2),
                        (green << 2) | (green >> 4),
                        (blue << 3) | (blue >> 2),
                        255,
                    ]);
                }
                (no, lo, hi)
            });
        }
        if frame.is_some() || redraw {
            if let Some((no, lo, hi)) = frame {
                let w = LCD as usize;
                shown = no;
                next_frame = now + frame_interval;
                if lo < hi {
                    display
                        .update(Rect::new(0, lo as i32, LCD, (hi - lo) as u32), &pixels[lo * w * 4..hi * w * 4], (LCD * 4) as usize)
                        .map_err(|error| error.to_string())?;
                }
                frames += 1;
            }
            canvas.set_draw_color(Color::BLACK);
            canvas.clear();
            let (plx, ply, plw) = PANEL_LCD;
            match (&full, &over) {
                (Some((_, tex)), _) if ctl.screen != Screen::Live => canvas.copy(tex, None, None)?,
                _ if ctl.panel && panel.is_some() => {
                    if let Some((_, tex)) = panel.as_ref() {
                        canvas.copy(tex, None, None)?;
                    }
                    match &over {
                        Some((_, tex)) if ctl.overlay => canvas.copy(tex, None, Rect::new(128, 0, LCD_PX, SCREEN_H))?,
                        _ => canvas.copy(&display, None, Rect::new(plx, ply, plw, plw))?,
                    }
                }
                (_, Some((_, tex))) if ctl.overlay => {
                    canvas.copy(tex, None, Rect::new(0, 0, LCD_PX, SCREEN_H))?;
                    canvas.copy(&side_tex, None, Rect::new(LCD_PX as i32, 0, SIDE_W, SCREEN_H))?;
                }
                _ => {
                    canvas.copy(&display, None, Rect::new(0, 0, LCD_PX, LCD_PX))?;
                    canvas.copy(&side_tex, None, Rect::new(LCD_PX as i32, 0, SIDE_W, SCREEN_H))?;
                }
            }
            canvas.present();
            drawing_time += now.elapsed();
            if first_frame && frame.is_some() {
                eprintln!("First LCD frame presented");
                first_frame = false;
            }
        }
        for request in test_requests() {
            if let Some(path) = request.strip_prefix("shot=") {
                // what is on the screen, put together here: the LCD at 3.2x (or the overlay) and
                // the column, or what is over the whole screen
                let mut shot = Surf::new(SCREEN_W as usize, SCREEN_H as usize);
                match (&full, &over) {
                    (Some((surf, _)), _) if ctl.screen != Screen::Live => shot.px.copy_from_slice(&surf.px),
                    _ if ctl.panel && panel.is_some() => {
                        if let Some((surf, _)) = panel.as_ref() {
                            shot.px.copy_from_slice(&surf.px);
                        }
                        let (plx, ply, plw) = PANEL_LCD;
                        let n = plw as usize;
                        for y in 0..n {
                            for x in 0..n {
                                let to = ((ply as usize + y) * SCREEN_W as usize + plx as usize + x) * 4;
                                let from = ((y * LCD as usize / n) * LCD as usize + x * LCD as usize / n) * 4;
                                shot.px[to..to + 4].copy_from_slice(&pixels[from..from + 4]);
                            }
                        }
                    }
                    _ => {
                        let overlay = over.as_ref().filter(|_| ctl.overlay).map(|o| &o.0);
                        for y in 0..SCREEN_H as usize {
                            for x in 0..LCD_PX as usize {
                                let to = (y * SCREEN_W as usize + x) * 4;
                                match overlay {
                                    Some(o) => shot.px[to..to + 4].copy_from_slice(&o.px[(y * LCD_PX as usize + x) * 4..][..4]),
                                    None => {
                                        let from = ((y * 5 / 16) * LCD as usize + x * 5 / 16) * 4;
                                        shot.px[to..to + 4].copy_from_slice(&pixels[from..from + 4]);
                                    }
                                }
                            }
                            let (to, from) = ((y * SCREEN_W as usize + LCD_PX as usize) * 4, y * SIDE_W as usize * 4);
                            shot.px[to..to + SIDE_W as usize * 4].copy_from_slice(&side.px[from..from + SIDE_W as usize * 4]);
                        }
                    }
                }
                eprintln!("Screenshot {path}: {:?}", gfx::bmp(Path::new(path), &shot));
            } else if request == "lcd" {
                // (what the firmware shows, as a number, and what was sent to it so far)
                let hash = fb_copy.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &p| (h ^ p as u64).wrapping_mul(0x0100_0000_01b3));
                let held: Vec<&str> = (0..14).filter(|&id| ctl.down[id] > 0).map(|id| BUTTONS[id]).collect();
                eprintln!(
                    "Test LCD: hash {hash:016x} at {:.2} s; encoder clicks sent {:?}, button and key presses {}, layer {:?}, latched {:#06x}, down {held:?}, focus {}, master {}, rec {}, overlay {}, navigate {}",
                    start.elapsed().as_secs_f64(),
                    ctl.sent,
                    ctl.presses,
                    ctl.layer(),
                    ctl.latched,
                    KNOBS[ctl.knob].0,
                    ctl.master,
                    ctl.rec,
                    ctl.overlay,
                    ctl.navigate
                );
            }
        }
        let elapsed = report_start.elapsed();
        if elapsed >= Duration::from_secs(5) {
            eprintln!(
                "Display: drawing {:.0}% of the SDL thread, {} LCD frames, {} empty audio queue events, {} LCD rows; controls drawn {} times in {:.1} ms",
                drawing_time.as_secs_f64() / elapsed.as_secs_f64() * 100.0,
                frames,
                shared.drains.load(Ordering::Relaxed) - drains_seen,
                rows_taken,
                side_draws,
                side_time.as_secs_f64() * 1000.0,
            );
            drains_seen = shared.drains.load(Ordering::Relaxed);
            rows_taken = 0;
            report_start = Instant::now();
            drawing_time = Duration::ZERO;
            frames = 0;
            (side_draws, side_time) = (0, Duration::ZERO);
        }
        thread::sleep(loop_sleep);
    }
}

/// (deep10) Where the emulator thread's wall time goes, per report window, for the log: a session
/// played by hand has had windows below real time with the thread only 88-89% "busy", which no
/// scripted run showed (docs/changes-from-upstream.md). The loop marks the end of each part of a
/// pass (`mark`); the thread's CPU time is read once per run of the machine (`pass_end`), so time
/// the thread was not on a CPU is known per pass and put on the part that took longest. Per
/// window: the scheduler's own figures for this thread and the core 1 worker (/proc, Linux), every
/// CPU's busy time, how the main thread waited for core 1 (`Machine::core1_waits`), the audio
/// queue's fill, and the longest single events. FM1_DIAG=0 leaves out the CPU-time reading, the
/// /proc reads and the lines (the marks stay: they are the "CPU emulation" figure).
mod diag {
    use std::time::Instant;

    pub const INPUT: usize = 0;
    pub const SIZE: usize = 1;
    pub const RUN: usize = 2;
    pub const QUEUE: usize = 3;
    pub const SLEEP: usize = 4;
    pub const LCD: usize = 5;
    pub const OTHER: usize = 6;
    const N: usize = 7;
    const NAMES: [&str; N] = ["input", "audio size call", "guest run", "audio queue call", "pacing sleep", "LCD hand-over", "other"];

    /// The scheduler's figures at a moment (zeros where /proc has none).
    #[derive(Default, Clone)]
    struct Snap {
        /// this thread: CPU ms (in 10 ms ticks), unused, voluntary and involuntary switches (the
        /// kernel here has no /proc/<tid>/schedstat, so time spent runnable is not known directly)
        own: [u64; 4],
        /// the core 1 worker: the same
        worker: [u64; 4],
        /// per CPU, in ms: busy (all but idle and iowait), of which interrupts
        cpus: Vec<[u64; 2]>,
    }

    fn thread_stat(task: &str) -> [u64; 4] {
        let mut out = [0u64; 4];
        if let Ok(t) = std::fs::read_to_string(format!("/proc/{task}/stat")) {
            // (user and system time in ticks of 10 ms, after the name in brackets)
            let mut f = t.rsplit_once(')').map_or("", |x| x.1).split_whitespace().skip(11).filter_map(|x| x.parse::<u64>().ok());
            out[0] = (f.next().unwrap_or(0) + f.next().unwrap_or(0)) * 10;
        }
        if let Ok(t) = std::fs::read_to_string(format!("/proc/{task}/status")) {
            let get = |k: &str| t.lines().find(|l| l.starts_with(k)).and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
            (out[2], out[3]) = (get("voluntary_ctxt_switches"), get("nonvoluntary_ctxt_switches"));
        }
        out
    }

    impl Snap {
        fn take(worker_tid: i32) -> Snap {
            let mut s = Snap { own: thread_stat("thread-self"), ..Snap::default() };
            if worker_tid != 0 {
                s.worker = thread_stat(&format!("self/task/{worker_tid}"));
            }
            if let Ok(t) = std::fs::read_to_string("/proc/stat") {
                for l in t.lines().filter(|l| l.starts_with("cpu") && !l.starts_with("cpu ")) {
                    // user nice system idle iowait irq softirq steal, in ticks of 10 ms
                    let v: Vec<u64> = l.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
                    if v.len() >= 8 {
                        s.cpus.push([(v[0] + v[1] + v[2] + v[5] + v[6] + v[7]) * 10, (v[5] + v[6]) * 10]);
                    }
                }
            }
            s
        }
    }

    /// The calling thread's CPU time in ns (a system call, ~1 us on the Brick).
    pub fn thread_cpu_ns() -> u64 {
        extern "C" {
            fn clock_gettime(clock: i32, ts: *mut [i64; 2]) -> i32;
        }
        const THREAD_CPUTIME: i32 = if cfg!(target_os = "linux") { 3 } else { 16 };
        let mut ts = [0i64; 2];
        // SAFETY: a plain system call with a valid pointer (timespec: two 64-bit words here)
        unsafe { clock_gettime(THREAD_CPUTIME, &mut ts) };
        ts[0] as u64 * 1_000_000_000 + ts[1] as u64
    }

    pub struct Diag {
        /// when the run in view began, and whether the firmware has drawn or played anything yet
        started: Instant,
        alive: bool,
        on: bool,
        slot: Option<usize>,
        last: Instant,
        win_start: Instant,
        /// wall ns per part this window, and of that the ns the thread was not on a CPU
        win: [u64; N],
        off: [u64; N],
        /// wall ns per part since the last CPU-time reading
        pass: [u64; N],
        /// the longest single stretch of each part, ns
        longest: [u64; N],
        cpu_last: u64,
        cpu_win: u64,
        /// runs of the machine since the thread's CPU time was last read
        unread: u32,
        /// the longest time off a CPU between two readings of the thread's CPU time (one run of the
        /// machine if it took over 2 ms, else up to 16): ns, the part, ms into the window, guest ms
        stall: (u64, usize, u64, u64),
        /// the longest run of the machine: wall ns, the pass's CPU ns, instructions, ms into the window, guest ms
        step: (u64, u64, u64, u64, u64),
        /// in that run: core 1 waits, spins, yields; bodies compiled, compile ns, code drops,
        /// code-word writes, blocks built, build ns, instructions decoded
        step_why: [u64; 10],
        /// runs of the machine that took over 10 ms, and their total ns
        slow: (u32, u64),
        /// the guest time the longest run covered, and the most any run covered with how long it took (ms, ns)
        step_guest: u64,
        far: (u64, u64),
        /// `Machine::core1_waits` and `jit_churn` at the last run's end, and at the window's start
        seen: ([u64; 4], [u64; 7]),
        churn: [u64; 7],
        steps: u32,
        /// pacing sleeps: how many, ns asked for
        sleeps: (u32, u64),
        pub inputs: u32,
        /// the audio queue while playing: the last sample's time, bytes x ns, ns, least bytes, ns empty
        q_last: Instant,
        q_acc: u128,
        q_ns: u64,
        q_min: u32,
        q_empty: u64,
        snap: Snap,
        waits: [u64; 4],
    }

    impl Diag {
        pub fn new(slot: Option<usize>, waits: [u64; 4], churn: [u64; 7]) -> Diag {
            let on = std::env::var("FM1_DIAG").map_or(true, |v| v != "0");
            let now = Instant::now();
            let cpu = if on { thread_cpu_ns() } else { 0 };
            Diag {
                started: now,
                alive: false,
                on,
                slot,
                last: now,
                win_start: now,
                win: [0; N],
                off: [0; N],
                pass: [0; N],
                longest: [0; N],
                cpu_last: cpu,
                cpu_win: cpu,
                unread: 0,
                stall: (0, 0, 0, 0),
                step: (0, 0, 0, 0, 0),
                step_why: [0; 10],
                slow: (0, 0),
                step_guest: 0,
                far: (0, 0),
                seen: (waits, churn),
                churn,
                steps: 0,
                sleeps: (0, 0),
                inputs: 0,
                q_last: now,
                q_acc: 0,
                q_ns: 0,
                q_min: u32::MAX,
                q_empty: 0,
                snap: if on { Snap::take(slot.map_or(0, super::park::worker_tid)) } else { Snap::default() },
                waits,
            }
        }

        /// The part `seg` of a pass ends here. Returns its length in ns.
        #[inline]
        pub fn mark(&mut self, seg: usize) -> u64 {
            let now = Instant::now();
            let d = (now - self.last).as_nanos() as u64;
            self.last = now;
            self.win[seg] += d;
            self.pass[seg] += d;
            if d > self.longest[seg] {
                self.longest[seg] = d;
            }
            d
        }

        /// After a pacing sleep that asked for `asked` ns.
        pub fn slept(&mut self, asked: u64) {
            self.mark(SLEEP);
            self.sleeps = (self.sleeps.0 + 1, self.sleeps.1 + asked);
        }

        /// The audio device's queue as just read (bytes), weighted by the time since the last reading.
        #[inline]
        pub fn queue(&mut self, queued: u32, playing: bool) {
            let dt = (self.last - self.q_last).as_nanos() as u64;
            self.q_last = self.last;
            if playing && queued != u32::MAX {
                self.q_acc += queued as u128 * dt as u128;
                self.q_ns += dt;
                self.q_min = self.q_min.min(queued);
                if queued == 0 {
                    self.q_empty += dt;
                }
            }
        }

        /// After a run of the machine and the queueing of its samples: the thread's CPU time since
        /// the last such point against the wall time of the parts between (sleeps left out).
        #[inline]
        pub fn pass_end(&mut self, run_ns: u64, insns: u64, (before_ms, guest_ms): (u64, u64), waits: [u64; 4], churn: [u64; 7]) {
            self.steps += 1;
            self.unread += 1;
            let mut cpu_d = run_ns;
            // (the thread's CPU time is a system call, ~3 us on the Brick: read after a run that
            // took over 2 ms, where time off the CPU would show, and every 16th run otherwise;
            // 6,000 runs a window read every time were 0.5% of SHRUB's thread)
            if self.on && (run_ns > 2_000_000 || self.unread >= 16) {
                self.unread = 0;
                let cpu = thread_cpu_ns();
                cpu_d = cpu - self.cpu_last;
                self.cpu_last = cpu;
                let awake: u64 = self.pass.iter().sum::<u64>() - self.pass[SLEEP];
                let mut off = awake.saturating_sub(cpu_d);
                if off > 0 {
                    // the part that took longest first, then the run, then whatever is left
                    let big = (0..N).filter(|&i| i != SLEEP).max_by_key(|&i| self.pass[i]).unwrap_or(RUN);
                    if off > self.stall.0 {
                        self.stall = (off, big, self.win_start.elapsed().as_millis() as u64, guest_ms);
                    }
                    cpu_d = run_ns.saturating_sub(off);
                    for seg in [big, RUN, OTHER] {
                        let part = off.min(self.pass[seg]);
                        self.off[seg] += part;
                        self.pass[seg] -= part;
                        off -= part;
                    }
                }
                self.pass = [0; N];
            }
            if run_ns > self.step.0 {
                self.step_guest = guest_ms - before_ms;
                self.step = (run_ns, cpu_d, insns, self.win_start.elapsed().as_millis() as u64, guest_ms);
                let (w, c) = (&self.seen.0, &self.seen.1);
                self.step_why = [waits[0] - w[0], waits[1] - w[1], waits[2] - w[2], churn[0] - c[0], churn[1] - c[1], churn[2] - c[2], churn[3] - c[3], churn[4] - c[4], churn[5] - c[5], churn[6] - c[6]];
            }
            if guest_ms - before_ms > self.far.0 {
                self.far = (guest_ms - before_ms, run_ns);
            }
            if run_ns > 10_000_000 {
                self.slow = (self.slow.0 + 1, self.slow.1 + run_ns);
            }
            self.seen = (waits, churn);
        }

        /// The window's lines, at its end; the next window starts here. `waits`: the machine's
        /// `core1_waits` now; `lead`: the audio lead in bytes.
        #[allow(clippy::too_many_arguments)]
        pub fn report(&mut self, waits: [u64; 4], churn: [u64; 7], lead: u32, shared: &super::Shared, guest_ms: u64, seconds: f64, lcd_revision: u32, audio_halves: u64) {
            use std::sync::atomic::Ordering::Relaxed;
            // (the window's speed in hundredths of real time; has the firmware shown or played anything)
            let speed = (guest_ms as f64 / (10.0 * seconds)) as u32;
            let shows = lcd_revision != 0 || audio_halves > 0;
            // for the picker's list: how this firmware ran here (hundredths of real time)
            if shared.windows.fetch_add(1, Relaxed) == 0 {
                shared.speed_first.store(speed, Relaxed);
            }
            shared.speed_sum.fetch_add(speed as u64, Relaxed);
            // The watchdog: a firmware that has drawn nothing on the LCD and started no audio
            // FM1_WATCHDOG_SECS (default 20; 0: off) after its start does not run here. The run
            // ends (`stop`) and the picker says so, instead of a black screen for ever.
            // (testing: FM1_TEST_DEAD=1 takes every firmware for one that draws and plays nothing)
            self.alive = self.alive || (shows && std::env::var_os("FM1_TEST_DEAD").is_none());
            let watchdog = std::env::var("FM1_WATCHDOG_SECS").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(20);
            if !self.alive && watchdog > 0 && self.started.elapsed().as_secs() >= watchdog {
                eprintln!("Watchdog: no LCD activity and no audio {watchdog} s after the start: this firmware does not run here");
                shared.dead.store(true, Relaxed);
                shared.stop.store(true, Relaxed);
            }
            self.mark(OTHER);
            let wall = (self.last - self.win_start).as_nanos() as u64;
            let ms = |ns: u64| ns as f64 / 1e6;
            if self.on {
                let cpu = thread_cpu_ns();
                let snap = Snap::take(self.slot.map_or(0, super::park::worker_tid));
                let d = |a: &[u64; 4], b: &[u64; 4], i: usize| a[i].saturating_sub(b[i]);
                let (w, o) = (&self.win, &self.off);
                eprintln!(
                    "Thread time: wall {:.0} ms = guest run {:.0} (of it off-CPU {:.0}) + pacing sleep {:.0} ({} sleeps, {:.0} asked) + audio queue calls {:.1} + audio size calls {:.1} + LCD {:.1} + input {:.1} + other {:.1} (off-CPU outside the run {:.1}); thread CPU {:.0} ms, switches {} voluntary {} involuntary",
                    ms(wall), ms(w[RUN]), ms(o[RUN]), ms(w[SLEEP]), self.sleeps.0, ms(self.sleeps.1), ms(w[QUEUE]), ms(w[SIZE]), ms(w[LCD]), ms(w[INPUT]), ms(w[OTHER]),
                    ms(o.iter().sum::<u64>() - o[RUN]), ms(cpu - self.cpu_win), d(&snap.own, &self.snap.own, 2), d(&snap.own, &self.snap.own, 3),
                );
                let wd: Vec<u64> = (0..4).map(|i| waits[i] - self.waits[i].min(waits[i])).collect();
                eprintln!(
                    "Core 1: main waited ~{:.0} ms in {} waits ({:.2} M spins, {} yields); worker CPU {} ms, switches {} voluntary {} involuntary",
                    ms(wd[3] * 31), wd[0], wd[1] as f64 / 1e6, wd[2], d(&snap.worker, &self.snap.worker, 0),
                    d(&snap.worker, &self.snap.worker, 2), d(&snap.worker, &self.snap.worker, 3),
                );
                let cd: Vec<u64> = (0..7).map(|i| churn[i] - self.churn[i].min(churn[i])).collect();
                eprintln!(
                    "New code: {} blocks built in {:.0} ms ({} instructions decoded; of it {} bodies compiled in {:.0} ms), compiled code dropped {} times, {} writes to code words; {} runs over 10 ms, {:.0} ms in all; the run that covered most guest time: {} ms in {:.1} ms",
                    cd[4], ms(cd[5]), cd[6], cd[0], ms(cd[1]), cd[2], cd[3], self.slow.0, ms(self.slow.1), self.far.0, ms(self.far.1),
                );
                if snap.cpus.len() == self.snap.cpus.len() && !snap.cpus.is_empty() {
                    let col = |i: usize| snap.cpus.iter().zip(&self.snap.cpus).map(|(a, b)| a[i].saturating_sub(b[i]).to_string()).collect::<Vec<_>>().join(" ");
                    eprintln!("CPUs busy ms: {} (of it interrupts: {})", col(0), col(1));
                }
                let q = |bytes: f64| bytes * 10.0 / (4.0 * 441.0);
                eprintln!(
                    "Audio queue: min {:.0} ms, mean {:.0} ms, empty for {:.0} ms, lead {} ms; {} inputs applied; {} runs of the machine",
                    if self.q_min == u32::MAX { 0.0 } else { q(self.q_min as f64) }, if self.q_ns == 0 { 0.0 } else { q(self.q_acc as f64 / self.q_ns as f64) }, ms(self.q_empty), lead * 10 / (4 * 441), self.inputs, self.steps,
                );
                eprintln!(
                    "Longest: run {:.1} ms covering {} guest ms (on the CPU ~{:.1} ms, {} k insns; in it {} core 1 waits with {} k spins and {} yields, {} blocks built in {:.1} ms with {} instructions decoded, {} code drops, {} code-word writes) at {:.2} s, guest {} ms; off-CPU {:.1} ms in {} at {:.2} s, guest {} ms; sleep {:.1} ms; audio queue call {:.2} ms; audio size call {:.2} ms; LCD {:.2} ms; input {:.2} ms",
                    ms(self.step.0), self.step_guest, ms(self.step.1), self.step.2 / 1000, self.step_why[0], self.step_why[1] / 1000, self.step_why[2], self.step_why[7], ms(self.step_why[8]), self.step_why[9], self.step_why[5], self.step_why[6], self.step.3 as f64 / 1e3, self.step.4,
                    ms(self.stall.0), NAMES[self.stall.1], self.stall.2 as f64 / 1e3, self.stall.3,
                    ms(self.longest[SLEEP]), ms(self.longest[QUEUE]), ms(self.longest[SIZE]), ms(self.longest[LCD]), ms(self.longest[INPUT]),
                );
                self.snap = snap;
                self.cpu_win = cpu;
            }
            (self.win, self.off, self.longest) = ([0; N], [0; N], [0; N]);
            (self.stall, self.step, self.steps, self.sleeps, self.inputs) = ((0, 0, 0, 0), (0, 0, 0, 0, 0), 0, (0, 0), 0);
            (self.q_acc, self.q_ns, self.q_min, self.q_empty) = (0, 0, u32::MAX, 0);
            self.waits = waits;
            self.churn = churn;
            (self.step_why, self.slow, self.step_guest, self.far) = ([0; 10], (0, 0), 0, (0, 0));
            self.win_start = self.last;
            // (the lines themselves: the new window's "other")
            self.mark(OTHER);
        }
    }
}

/// While a firmware runs in view (`run_live`): the test pad (FM1_TEST_PAD) plays only then.
struct Live;
static LIVE: AtomicBool = AtomicBool::new(false);

impl Live {
    fn enter() -> Live {
        LIVE.store(true, Ordering::SeqCst);
        Live
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        LIVE.store(false, Ordering::SeqCst);
    }
}

/// (testing, deep10) FM1_TEST_PAD=<part>,<part>,...: a thread plays the controller through SDL's
/// own event queue (`SDL_PushEvent`), so the input takes the path a real button takes from there:
/// the SDL thread's poll, `panel_action`, the command channel, the emulator thread. FM1_TEST_KEYS,
/// by contrast, puts its events into the machine's own script. From 1 s after a firmware is
/// chosen, by a fixed pseudo-random sequence:
/// `notes`: the two note buttons at irregular times (gaps of 40-450 ms, held 30-400 ms, sometimes
/// both at once, and a pause of 1-2.5 s now and then); `enc`: bursts of 3-12 encoder clicks (d-pad
/// left/right/up/down) 25-60 ms apart every 2-5 s; `panel`: HOME, EDIT or FX pressed every 3-7 s;
/// `start`: PLAY pressed once at 2 s. Buttons are named as `Controls` sees them (the layout
/// switch is undone here). With the layered controls `panel` holds L2 and presses HOME, EDIT or
/// the button under the cursor; the note buttons are two of the four.
fn test_pad(sdl: &sdl2::Sdl) -> Result<(), String> {
    let Ok(parts) = std::env::var("FM1_TEST_PAD") else { return Ok(()) };
    let sender = sdl.event()?.event_sender();
    let has = |k: &str| parts.split(',').any(|p| p == k);
    let (notes, enc, panel, play) = (has("notes"), has("enc"), has("panel"), has("start"));
    let classic = std::env::var("FM1_CONTROLS").is_ok_and(|v| v == "classic");
    eprintln!("Test pad: {parts} (controller events pushed through SDL's queue)");
    thread::Builder::new()
        .name("fm1-testpad".into())
        .spawn(move || {
            let mut seed = 0x2545_f491_4f6c_dd1du64;
            let mut rnd = move |lo: u64, hi: u64| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                lo + seed % (hi - lo + 1)
            };
            // (what `controller_button` will turn back)
            let wire = |b: Button| controller_button(b);
            loop {
                while !LIVE.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(20));
                }
                let t0 = Instant::now();
                // the script from here: (ms, button, down), built 10 minutes ahead and sorted
                let mut script: Vec<(u64, Button, bool)> = Vec::new();
                if play {
                    script.extend([(2000, Button::Start, true), (2100, Button::Start, false)]);
                }
                if notes {
                    let (mut t, mut free) = (1000u64, [0u64; 2]);
                    while t < 600_000 {
                        let both = rnd(0, 5) == 0;
                        let held = rnd(30, 400);
                        for (i, b) in [Button::X, Button::Y].into_iter().enumerate() {
                            if (both || rnd(0, 1) == i as u64) && free[i] <= t {
                                script.extend([(t, b, true), (t + held, b, false)]);
                                free[i] = t + held + 20;
                            }
                        }
                        t += if rnd(0, 14) == 0 { rnd(1000, 2500) } else { rnd(40, 450) };
                    }
                }
                if enc {
                    let mut t = 1500u64;
                    while t < 600_000 {
                        let b = [Button::DPadLeft, Button::DPadRight, Button::DPadUp, Button::DPadDown][rnd(0, 3) as usize];
                        for _ in 0..rnd(3, 12) {
                            script.extend([(t, b, true), (t + 15, b, false)]);
                            t += rnd(25, 60);
                        }
                        t += rnd(2000, 5000);
                    }
                }
                if panel {
                    let mut t = 3000u64;
                    while t < 600_000 {
                        if classic {
                            let b = [Button::A, Button::B, Button::LeftShoulder][rnd(0, 2) as usize];
                            script.extend([(t, b, true), (t + 90, b, false)]);
                        } else {
                            // (the layers: L2 held, written here as the left stick's button, and
                            // HOME (B), EDIT (X) or the button under the cursor (A) pressed)
                            let b = [Button::B, Button::X, Button::A][rnd(0, 2) as usize];
                            script.extend([(t, Button::LeftStick, true), (t + 30, b, true), (t + 120, b, false), (t + 150, Button::LeftStick, false)]);
                        }
                        t += rnd(3000, 7000);
                    }
                }
                script.sort_by_key(|e| (e.0, !e.2));
                let mut sent = 0u32;
                for (ms, button, down) in script {
                    while LIVE.load(Ordering::SeqCst) && (t0.elapsed().as_millis() as u64) < ms {
                        thread::sleep(Duration::from_millis(2));
                    }
                    if !LIVE.load(Ordering::SeqCst) {
                        break;
                    }
                    let button = wire(button);
                    let event = if button == Button::LeftStick {
                        Event::ControllerAxisMotion { timestamp: 0, which: 0, axis: Axis::TriggerLeft, value: if down { 32_767 } else { 0 } }
                    } else if down { Event::ControllerButtonDown { timestamp: 0, which: 0, button } } else { Event::ControllerButtonUp { timestamp: 0, which: 0, button } };
                    match sender.push_event(event) {
                        Ok(()) => sent += 1,
                        Err(error) if sent == 0 => eprintln!("Test pad: push failed: {error}"),
                        Err(_) => {}
                    }
                }
                eprintln!("Test pad: {sent} events pushed");
                while LIVE.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(20));
                }
            }
        })
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// Hardware counters of the calling thread (FM1_PMU=<hex event,...>: cycles first, then the raw
/// events), for testing; nothing elsewhere or without the variable.
mod pmu {
    pub struct Counters(Vec<i32>);
    #[cfg(target_os = "linux")]
    extern "C" {
        fn syscall(n: i64, ...) -> i64;
        fn read(fd: i32, buf: *mut std::ffi::c_void, n: usize) -> isize;
    }
    impl Counters {
        pub fn open() -> Counters {
            let mut v = Vec::new();
            #[cfg(target_os = "linux")]
            if let Ok(list) = std::env::var("FM1_PMU") {
                let evs = std::iter::once((0u32, 0u64)).chain(list.split(',').filter_map(|x| u64::from_str_radix(x.trim().trim_start_matches("0x"), 16).ok()).map(|e| (4u32, e)));
                for (typ, config) in evs {
                    // perf_event_attr: type, size, config, ..., flags (exclude_kernel, exclude_hv)
                    let mut a = [0u64; 16];
                    a[0] = typ as u64 | (128u64 << 32);
                    a[1] = config;
                    a[5] = 1 << 5 | 1 << 6;
                    // SAFETY: perf_event_open(attr, this thread, any cpu, no group, no flags)
                    let fd = unsafe { syscall(241, a.as_ptr(), 0i64, -1i64, -1i64, 0i64) } as i32;
                    v.push(fd);
                }
            }
            Counters(v)
        }
        pub fn read(&self) -> Vec<u64> {
            self.0.iter().map(|&fd| {
                let mut x = 0u64;
                #[cfg(target_os = "linux")]
                // SAFETY: an 8-byte read of a counter
                if fd >= 0 { unsafe { read(fd, &mut x as *mut u64 as *mut std::ffi::c_void, 8) }; }
                let _ = fd;
                x
            }).collect()
        }
    }
}

/// The core 1 worker's first act (`fm1_soc::par::WORKER_START`): find the machine it belongs to,
/// go where that machine wants its worker, and stop at once if the machine is parked.
fn worker_start() {
    match park::Slot::of_thread() {
        Some(slot) => {
            let tune = park::register_worker(slot);
            apply_tune("fm1-core1", 0, tune, false);
            park::wait_while_parked(slot);
        }
        None => tune_thread("fm1-core1", "FM1_CORE1_CPU"),
    }
}

/// Parking a machine's core 1 worker. The worker (fm1-soc's `par`) spins and yields while it has no
/// run in hand, for ever: a parked machine would keep a CPU busy. The core is not changed for
/// this. Instead the worker's start hook notes the thread in its machine's slot, and to park it
/// the emulator thread sends that thread SIGUSR1, whose handler waits (a futex on Linux) until the
/// slot's park word is cleared. This is done only between two `Machine::run` calls, when the
/// worker has no run in hand and holds nothing.
///
/// A worker finds its slot without help from the core: a new thread inherits the signal mask of
/// the thread that made it, and each emulator thread blocks its slot's number as a pattern of
/// three signals nothing here uses (SIGUSR2, SIGWINCH, SIGURG).
mod park {
    use super::Tune;
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering::SeqCst};

    #[cfg(target_os = "linux")]
    mod sig {
        pub const USR1: i32 = 10;
        pub const MARKS: [i32; 3] = [12, 28, 23];
        pub const SETMASK: i32 = 2;
    }
    #[cfg(not(target_os = "linux"))]
    mod sig {
        pub const USR1: i32 = 30;
        pub const MARKS: [i32; 3] = [31, 28, 16];
        pub const SETMASK: i32 = 3;
    }

    extern "C" {
        fn pthread_self() -> usize;
        fn pthread_kill(thread: usize, sig: i32) -> i32;
        fn pthread_sigmask(how: i32, set: *const [u64; 16], old: *mut [u64; 16]) -> i32;
        fn signal(sig: i32, handler: usize) -> usize;
    }

    struct State {
        taken: AtomicBool,
        /// the worker's pthread id (0: no worker) and Linux thread id
        worker: AtomicUsize,
        worker_tid: AtomicI32,
        /// 1: the worker is to stop (the futex word)
        parked: AtomicU32,
        /// where the worker is to run: set (1), CPU (-1: any), nice, SCHED_FIFO priority (0: none)
        tune: [AtomicI32; 4],
    }
    #[allow(clippy::declare_interior_mutable_const)]
    const EMPTY: State = State {
        taken: AtomicBool::new(false),
        worker: AtomicUsize::new(0),
        worker_tid: AtomicI32::new(0),
        parked: AtomicU32::new(0),
        tune: [AtomicI32::new(0), AtomicI32::new(0), AtomicI32::new(0), AtomicI32::new(0)],
    };
    /// (7: the numbers 1 to 7 in three signals; two machines boot behind the picker, and dropped
    /// ones may still be on their way out when the next start)
    static SLOTS: [State; 7] = [EMPTY; 7];

    /// A machine's slot, held by its emulator thread for the thread's life.
    pub struct Slot(pub usize);

    impl Slot {
        pub fn take() -> Option<Slot> {
            let n = SLOTS.iter().position(|s| s.taken.compare_exchange(false, true, SeqCst, SeqCst).is_ok())?;
            SLOTS[n].parked.store(0, SeqCst);
            Some(Slot(n))
        }

        /// Mark the calling (emulator) thread with the slot's number.
        pub fn mark_thread(&self) {
            let mut mask = [0u64; 16];
            // SAFETY: reads, then sets, the calling thread's signal mask
            unsafe {
                pthread_sigmask(sig::SETMASK, std::ptr::null(), &mut mask);
                for (bit, s) in sig::MARKS.iter().enumerate() {
                    mask[0] &= !(1 << (s - 1));
                    mask[0] |= (((self.0 + 1) >> bit & 1) as u64) << (s - 1);
                }
                pthread_sigmask(sig::SETMASK, &mask, std::ptr::null_mut());
            }
        }

        /// The slot whose mark the calling thread carries.
        pub fn of_thread() -> Option<usize> {
            let mut mask = [0u64; 16];
            // SAFETY: reads the calling thread's signal mask
            unsafe { pthread_sigmask(sig::SETMASK, std::ptr::null(), &mut mask) };
            let n = sig::MARKS.iter().enumerate().fold(0, |n, (bit, s)| n | ((mask[0] >> (s - 1) & 1) as usize) << bit);
            (n > 0).then(|| n - 1)
        }

        /// Where the machine's worker is to run (a worker started later reads it).
        pub fn set_tune(&self, tune: Option<Tune>) {
            let t = &SLOTS[self.0].tune;
            t[0].store(tune.is_some() as i32, SeqCst);
            if let Some(tune) = tune {
                t[1].store(tune.cpu.map_or(-1, |c| c as i32), SeqCst);
                t[2].store(tune.nice, SeqCst);
                t[3].store(tune.rt.unwrap_or(0), SeqCst);
            }
        }

        /// Move a worker that runs already to where `set_tune` said.
        pub fn retune_worker(&self) {
            let tid = self.worker_tid();
            if tid != 0 {
                super::apply_tune("fm1-core1", tid, tune_of(self.0), true);
            }
        }

        pub fn worker_tid(&self) -> i32 {
            worker_tid(self.0)
        }

        pub fn has_worker(&self) -> bool {
            SLOTS[self.0].worker.load(SeqCst) != 0
        }

        /// Stop the worker, now if it runs, and at its start if it starts later.
        pub fn park_worker(&self) {
            let s = &SLOTS[self.0];
            s.parked.store(1, SeqCst);
            let worker = s.worker.load(SeqCst);
            if worker != 0 {
                // SAFETY: a live thread: the worker ends only when this (emulator) thread drops
                // its machine
                unsafe { pthread_kill(worker, sig::USR1) };
            }
        }

        pub fn unpark_worker(&self) {
            let s = &SLOTS[self.0];
            s.parked.store(0, SeqCst);
            wake(&s.parked);
        }
    }

    impl Drop for Slot {
        fn drop(&mut self) {
            SLOTS[self.0].taken.store(false, SeqCst);
        }
    }

    pub fn worker_tid(slot: usize) -> i32 {
        SLOTS[slot].worker_tid.load(SeqCst)
    }

    fn tune_of(slot: usize) -> Option<Tune> {
        let t = &SLOTS[slot].tune;
        (t[0].load(SeqCst) != 0).then(|| Tune {
            cpu: usize::try_from(t[1].load(SeqCst)).ok(),
            nice: t[2].load(SeqCst),
            rt: Some(t[3].load(SeqCst)).filter(|&p| p > 0),
        })
    }

    /// Takes the worker out of its slot when its thread ends.
    struct Registered(usize);
    impl Drop for Registered {
        fn drop(&mut self) {
            SLOTS[self.0].worker.store(0, SeqCst);
            SLOTS[self.0].worker_tid.store(0, SeqCst);
        }
    }
    thread_local! {
        static REGISTERED: std::cell::RefCell<Option<Registered>> = const { std::cell::RefCell::new(None) };
    }

    /// On the worker thread: note it in its slot. Returns where it is to run.
    pub fn register_worker(slot: usize) -> Option<Tune> {
        let s = &SLOTS[slot];
        s.worker_tid.store(super::os_tid(), SeqCst);
        // SAFETY: the calling thread's id
        s.worker.store(unsafe { pthread_self() }, SeqCst);
        REGISTERED.with(|r| *r.borrow_mut() = Some(Registered(slot)));
        tune_of(slot)
    }

    /// On the worker thread, after `register_worker`: a worker that starts while its machine parks
    /// (the park word is set first, the worker noted first: one of the two sides sees the other).
    pub fn wait_while_parked(slot: usize) {
        let s = &SLOTS[slot];
        while s.parked.load(SeqCst) == 1 {
            wait(&s.parked);
        }
    }

    /// SIGUSR1, on a worker thread: wait while its slot is parked. (Only system calls and atomics.)
    extern "C" fn on_park(_sig: i32) {
        // SAFETY: the calling thread's id
        let me = unsafe { pthread_self() };
        if let Some(s) = SLOTS.iter().find(|s| s.worker.load(SeqCst) == me) {
            while s.parked.load(SeqCst) == 1 {
                wait(&s.parked);
            }
        }
    }

    pub fn install() {
        // SAFETY: a handler that makes system calls and reads atomics only
        unsafe { signal(sig::USR1, on_park as extern "C" fn(i32) as usize) };
    }

    #[cfg(target_os = "linux")]
    const SYS_FUTEX: i64 = if cfg!(target_arch = "aarch64") { 98 } else { 202 };

    /// Sleep while `word` is 1 (it may return early).
    #[cfg(target_os = "linux")]
    fn wait(word: &AtomicU32) {
        extern "C" {
            fn syscall(n: i64, ...) -> i64;
        }
        // SAFETY: FUTEX_WAIT on a static word, no timeout
        unsafe { syscall(SYS_FUTEX, word as *const AtomicU32, 0i64, 1i64, 0i64, 0i64, 0i64) };
    }

    #[cfg(target_os = "linux")]
    fn wake(word: &AtomicU32) {
        extern "C" {
            fn syscall(n: i64, ...) -> i64;
        }
        // SAFETY: FUTEX_WAKE on a static word
        unsafe { syscall(SYS_FUTEX, word as *const AtomicU32, 1i64, i32::MAX as i64, 0i64, 0i64, 0i64) };
    }

    /// (elsewhere, for testing on the Mac: a short sleep, polled)
    #[cfg(not(target_os = "linux"))]
    fn wait(_word: &AtomicU32) {
        extern "C" {
            fn nanosleep(req: *const [i64; 2], rem: *mut [i64; 2]) -> i32;
        }
        // SAFETY: a 2 ms sleep
        unsafe { nanosleep(&[0, 2_000_000], std::ptr::null_mut()) };
    }

    #[cfg(not(target_os = "linux"))]
    fn wake(_word: &AtomicU32) {}
}

/// (testing) What a test script asked of the loop that draws (`shot=<path>`, `lcd`), taken by it.
static TEST_REQUESTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn test_requests() -> Vec<String> {
    TEST_REQUESTS.lock().map(|mut r| std::mem::take(&mut *r)).unwrap_or_default()
}

/// (testing) FM1_TEST_SCRIPT=<ms>:<what>;<ms>:<what>;...: at that many ms after the start of the
/// program (the picker and a running firmware alike), through SDL's event queue as `test_pad`
/// does. <what>: a button's name (up down left right A B X Y L1 R1 L2 R2 start select menu L3 R3
/// F1 F2) for a press of 60 ms, with `+` or `-` after it for the press or the release alone
/// (F1/F2 go where evdev's would); `lx=<v>` (`ly` `rx` `ry`) moves a stick axis to v
/// (-32768..32767); `slider=<0|1>` moves the slider; `shot=<path>` writes what is on the screen as
/// a BMP; `lcd` logs a hash of the LCD and what was sent to the firmware; `quit` ends the program.
fn test_script(sdl: &sdl2::Sdl) -> Result<(), String> {
    let Ok(text) = std::env::var("FM1_TEST_SCRIPT") else { return Ok(()) };
    let sender = sdl.event()?.event_sender();
    let mut script: Vec<(u64, String)> = Vec::new();
    for (ms, what) in text.split(';').filter_map(|part| part.trim().split_once(':')).filter_map(|(ms, what)| Some((ms.trim().parse::<u64>().ok()?, what.trim()))) {
        match PADS.iter().find(|p| p.0.eq_ignore_ascii_case(what)) {
            Some((name, _)) => script.extend([(ms, format!("{name}+")), (ms + 60, format!("{name}-"))]),
            None => script.push((ms, what.to_string())),
        }
    }
    script.sort_by_key(|e| e.0);
    eprintln!("Test script: {} steps", script.len());
    let t0 = Instant::now();
    thread::Builder::new()
        .name("fm1-testscript".into())
        .spawn(move || {
            for (ms, what) in script {
                // (few wake-ups while the next step is far off: a run is measured meanwhile)
                loop {
                    let left = ms.saturating_sub(t0.elapsed().as_millis() as u64);
                    if left == 0 {
                        break;
                    }
                    thread::sleep(Duration::from_millis(left.min(100)));
                }
                let pad = what.strip_suffix(['+', '-']).and_then(|name| PADS.iter().find(|p| p.0.eq_ignore_ascii_case(name)));
                let axis = what.split_once('=').and_then(|(k, v)| Some((k, v.parse::<i32>().ok()?)));
                let event = match (pad, axis) {
                    (Some(&(_, pad)), _) => {
                        let down = what.ends_with('+');
                        let button = match pad {
                            Pad::Up => Button::DPadUp,
                            Pad::Down => Button::DPadDown,
                            Pad::Left => Button::DPadLeft,
                            Pad::Right => Button::DPadRight,
                            Pad::A => Button::A,
                            Pad::B => Button::B,
                            Pad::X => Button::X,
                            Pad::Y => Button::Y,
                            Pad::L1 => Button::LeftShoulder,
                            Pad::R1 => Button::RightShoulder,
                            Pad::Start => Button::Start,
                            Pad::Select => Button::Back,
                            Pad::L3 => Button::LeftStick,
                            Pad::R3 => Button::RightStick,
                            Pad::F1 | Pad::F2 => {
                                let conf = evin::conf();
                                evin::test_event(1, if pad == Pad::F1 { conf.f1 } else { conf.f2 }, down as i32);
                                continue;
                            }
                            _ => Button::Guide,
                        };
                        match pad {
                            Pad::L2 | Pad::R2 => Event::ControllerAxisMotion { timestamp: 0, which: 0, axis: if pad == Pad::L2 { Axis::TriggerLeft } else { Axis::TriggerRight }, value: if down { 32_767 } else { 0 } },
                            // (what `controller_button` will turn back)
                            _ if down => Event::ControllerButtonDown { timestamp: 0, which: 0, button: controller_button(button) },
                            _ => Event::ControllerButtonUp { timestamp: 0, which: 0, button: controller_button(button) },
                        }
                    }
                    (None, Some(("slider", v))) => {
                        evin::test_event(5, evin::conf().slider, v);
                        continue;
                    }
                    (None, Some((k @ ("lx" | "ly" | "rx" | "ry"), v))) => {
                        let axis = match k {
                            "lx" => Axis::LeftX,
                            "ly" => Axis::LeftY,
                            "rx" => Axis::RightX,
                            _ => Axis::RightY,
                        };
                        Event::ControllerAxisMotion { timestamp: 0, which: 0, axis, value: v.clamp(-32768, 32767) as i16 }
                    }
                    _ if what == "quit" => Event::Quit { timestamp: 0 },
                    _ => {
                        if let Ok(mut requests) = TEST_REQUESTS.lock() {
                            requests.push(what);
                        }
                        continue;
                    }
                };
                if let Err(error) = sender.push_event(event) {
                    eprintln!("Test script: push failed: {error}");
                }
            }
        })
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// Drawing into a buffer of the port's own (RGBA, as SDL's RGBA32 textures take it): rectangles
/// and text in font8x8's 8x8 glyphs (public domain; its Basic Latin, Latin-1 and Greek blocks)
/// at whole multiples of their size. The picker, the column beside the LCD and the help are drawn
/// here and uploaded as textures when they change (drawing text as SDL points cost the emulator
/// speed: section 12).
mod gfx {
    use font8x8::{UnicodeFonts, BASIC_FONTS, GREEK_FONTS, LATIN_FONTS};

    pub type Rgb = [u8; 3];
    pub const FG: Rgb = [220, 237, 228];
    pub const DIM: Rgb = [128, 158, 146];
    pub const SEL: Rgb = [44, 80, 68];
    pub const AMBER: Rgb = [245, 185, 70];
    pub const GREEN: Rgb = [110, 220, 130];
    pub const RED: Rgb = [240, 110, 100];
    pub const BLUE: Rgb = [120, 168, 250];

    pub struct Surf {
        pub w: usize,
        pub h: usize,
        pub px: Vec<u8>,
    }

    impl Surf {
        pub fn new(w: usize, h: usize) -> Surf {
            let mut px = vec![0; w * h * 4];
            px.chunks_exact_mut(4).for_each(|p| p[3] = 255);
            Surf { w, h, px }
        }

        pub fn clear(&mut self, c: Rgb) {
            self.px.chunks_exact_mut(4).for_each(|p| p[..3].copy_from_slice(&c));
        }

        pub fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, c: Rgb) {
            let (x0, x1) = (x.clamp(0, self.w as i32) as usize, (x + w).clamp(0, self.w as i32) as usize);
            let (y0, y1) = (y.clamp(0, self.h as i32) as usize, (y + h).clamp(0, self.h as i32) as usize);
            for row in y0..y1 {
                self.px[(row * self.w + x0) * 4..(row * self.w + x1) * 4].chunks_exact_mut(4).for_each(|p| p[..3].copy_from_slice(&c));
            }
        }

        /// (u1) A filled circle.
        pub fn disc(&mut self, cx: i32, cy: i32, r: i32, c: Rgb) {
            for dy in -r..=r {
                let dx = ((r * r - dy * dy) as f32).sqrt() as i32;
                self.rect(cx - dx, cy + dy, 2 * dx + 1, 1, c);
            }
        }

        /// (u1) A circle's outline, `t` thick.
        pub fn ring(&mut self, cx: i32, cy: i32, r: i32, t: i32, c: Rgb) {
            for dy in -r..=r {
                let outer = ((r * r - dy * dy) as f32).sqrt() as i32;
                let ri = r - t;
                let inner = if dy.abs() < ri { ((ri * ri - dy * dy) as f32).sqrt() as i32 } else { -1 };
                if inner < 0 {
                    self.rect(cx - outer, cy + dy, 2 * outer + 1, 1, c);
                } else {
                    self.rect(cx - outer, cy + dy, outer - inner, 1, c);
                    self.rect(cx + inner + 1, cy + dy, outer - inner, 1, c);
                }
            }
        }

        /// (u1) A rectangle with rounded corners (radius: half its height, at most 8).
        pub fn round(&mut self, x: i32, y: i32, w: i32, h: i32, c: Rgb) {
            let r = (h / 2).min(8);
            for row in 0..h {
                let d = if row < r { r - row } else if row >= h - r { row - (h - r) + 1 } else { 0 };
                let cut = if d > 0 { r - ((r * r - d * d) as f32).sqrt() as i32 } else { 0 };
                self.rect(x + cut, y + row, w - 2 * cut, 1, c);
            }
        }

        /// `s` from (x, y) down and right, each glyph 8 x `scale` pixels square.
        pub fn text(&mut self, mut x: i32, y: i32, scale: i32, c: Rgb, s: &str) {
            for ch in s.chars() {
                for (row, bits) in glyph(ch).into_iter().enumerate() {
                    for col in (0..8).filter(|col| bits & (1 << col) != 0) {
                        self.rect(x + col * scale, y + row as i32 * scale, scale, scale, c);
                    }
                }
                x += 8 * scale;
            }
        }
    }

    fn glyph(ch: char) -> [u8; 8] {
        let ch = match ch {
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            '\u{2018}' | '\u{2019}' | '\u{2032}' => '\'',
            '\u{201c}' | '\u{201d}' | '\u{2033}' => '"',
            '\u{a0}' | '\u{2009}' | '\u{202f}' => ' ',
            ch => ch,
        };
        BASIC_FONTS.get(ch).or_else(|| LATIN_FONTS.get(ch)).or_else(|| GREEK_FONTS.get(ch)).or_else(|| BASIC_FONTS.get('?')).unwrap_or([0; 8])
    }

    /// `s` in at most `cols` letters: cut with ".." if longer.
    pub fn fit(s: &str, cols: usize) -> String {
        if s.chars().count() <= cols {
            return s.to_string();
        }
        s.chars().take(cols.saturating_sub(2)).chain("..".chars()).collect()
    }

    /// `s` in lines of at most `cols` letters, broken at spaces; at most `most` lines, the last
    /// cut with ".." if there is more.
    pub fn wrap(s: &str, cols: usize, most: usize) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        let mut line = String::new();
        for word in s.split_whitespace() {
            let mut word: String = word.into();
            // (a word longer than a line: in pieces)
            while word.chars().count() > cols {
                if !line.is_empty() {
                    lines.push(std::mem::take(&mut line));
                }
                lines.push(word.chars().take(cols).collect());
                word = word.chars().skip(cols).collect();
            }
            if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > cols {
                lines.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line += &word;
        }
        if !line.is_empty() {
            lines.push(line);
        }
        if lines.len() > most {
            lines.truncate(most);
            if let Some(last) = lines.last_mut() {
                *last = fit(&format!("{last}  .."), cols).replace("....", "..");
            }
        }
        lines
    }

    // (u2, u3) The picker's fonts, both SIL Open Font License 1.1 (font/OFL-*.txt): Barlow
    // SemiBold at 16, 20 and 26 px, Bold at 22, 34, 44 and 104 px (that one capitals and digits
    // only), and Press Start 2P (the hub's pixel font for headings) at 16 and 24 px with hard
    // edges; printable ASCII, rasterised once into font/fonts.atlas by font/atlasgen.rs (ab_glyph,
    // on the Mac).
    pub const S16: usize = 0;
    pub const S20: usize = 1;
    pub const S26: usize = 2;
    pub const B34: usize = 3;
    pub const B44: usize = 4;
    pub const MONO: usize = 5;
    pub const PX16: usize = 6;
    pub const PX24: usize = 7;
    pub const B22: usize = 8;
    static ATLAS: &[u8] = include_bytes!("../font/fonts.atlas");

    struct Face {
        line: i32,
        /// advance, left, top (from the line's top), width, height, where its pixels start
        g: Vec<(i32, i32, i32, usize, usize, usize)>,
    }

    fn faces() -> &'static [Face] {
        static FACES: std::sync::OnceLock<Vec<Face>> = std::sync::OnceLock::new();
        FACES.get_or_init(|| {
            let a = ATLAS;
            let mut at = 5;
            let mut out = Vec::new();
            for _ in 0..a[4] {
                let line = u16::from_le_bytes([a[at + 2], a[at + 3]]) as i32;
                at += 6;
                let mut g = Vec::with_capacity(95);
                for _ in 0..95 {
                    let (w, h) = (a[at + 3] as usize, a[at + 4] as usize);
                    g.push((a[at] as i32, a[at + 1] as i8 as i32, a[at + 2] as i8 as i32, w, h, at + 5));
                    at += 5 + w * h;
                }
                out.push(Face { line, g });
            }
            out
        })
    }

    fn gi(ch: char) -> usize {
        let ch = match ch {
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            '\u{2018}' | '\u{2019}' => '\'',
            '\u{201c}' | '\u{201d}' => '"',
            '\u{b7}' | '\u{2022}' => '\u{7f}',
            c if (' '..='~').contains(&c) => c,
            c if c.is_whitespace() => ' ',
            'À'..='Å' => 'A',
            'à'..='å' => 'a',
            'Ç' => 'C',
            'ç' => 'c',
            'È'..='Ë' => 'E',
            'è'..='ë' => 'e',
            'Ì'..='Ï' => 'I',
            'ì'..='ï' => 'i',
            'Ñ' => 'N',
            'ñ' => 'n',
            'Ò'..='Ö' | 'Ø' => 'O',
            'ò'..='ö' | 'ø' => 'o',
            'Ù'..='Ü' => 'U',
            'ù'..='ü' => 'u',
            'Ý' => 'Y',
            'ý' | 'ÿ' => 'y',
            'ß' => 's',
            _ => '?',
        };
        (ch as usize).saturating_sub(32).min(94)
    }

    /// The height of a line of text of this size.
    pub fn line_h(size: usize) -> i32 {
        faces()[size].line
    }

    /// How wide `s` is in this size (a middle dot is drawn as a small square).
    pub fn tw(size: usize, s: &str) -> i32 {
        let f = &faces()[size];
        s.chars().map(|c| if matches!(c, '\u{b7}' | '\u{2022}') { f.g[0].0 * 2 } else { f.g[gi(c)].0 }).sum()
    }

    /// `s` cut with ".." so it is at most `w` wide.
    pub fn fit_px(size: usize, s: &str, w: i32) -> String {
        if tw(size, s) <= w {
            return s.to_string();
        }
        let mut out: String = s.into();
        while !out.is_empty() && tw(size, &out) + tw(size, "..") > w {
            out.pop();
        }
        out.trim_end().to_string() + ".."
    }

    /// `s` in lines at most `w` wide, at most `most` of them.
    pub fn wrap_px(size: usize, s: &str, w: i32, most: usize) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        let mut line = String::new();
        for word in s.split_whitespace() {
            let next = if line.is_empty() { word.to_string() } else { format!("{line} {word}") };
            if tw(size, &next) > w && !line.is_empty() {
                lines.push(std::mem::replace(&mut line, word.to_string()));
            } else {
                line = next;
            }
        }
        if !line.is_empty() {
            lines.push(line);
        }
        if lines.len() > most {
            lines.truncate(most);
            if let Some(last) = lines.last_mut() {
                *last = fit_px(size, &format!("{last} ......"), w);
            }
        }
        lines.into_iter().map(|l| fit_px(size, &l, w)).collect()
    }

    /// A colour from a hue (0..360), saturation and value (0..1).
    pub fn hsv(h: f32, s: f32, v: f32) -> Rgb {
        let c = v * s;
        let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
        let (r, g, b) = match (h / 60.0) as u32 % 6 {
            0 => (c, x, 0.0),
            1 => (x, c, 0.0),
            2 => (0.0, c, x),
            3 => (0.0, x, c),
            4 => (x, 0.0, c),
            _ => (c, 0.0, x),
        };
        let m = v - c;
        [((r + m) * 255.0) as u8, ((g + m) * 255.0) as u8, ((b + m) * 255.0) as u8]
    }

    pub fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
        let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t.clamp(0.0, 1.0)) as u8;
        [f(a[0], b[0]), f(a[1], b[1]), f(a[2], b[2])]
    }

    impl Surf {
        /// (u2) A buffer that is all transparent.
        pub fn clear_new(w: usize, h: usize) -> Surf {
            Surf { w, h, px: vec![0; w * h * 4] }
        }

        /// One pixel, `c` over what is there with coverage `a`.
        #[inline]
        pub fn blend(&mut self, x: i32, y: i32, c: Rgb, a: u32) {
            if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 || a == 0 {
                return;
            }
            let p = &mut self.px[(y as usize * self.w + x as usize) * 4..][..4];
            let a = a.min(255);
            if p[3] == 0 {
                p[..3].copy_from_slice(&c);
                p[3] = a as u8;
                return;
            }
            for i in 0..3 {
                p[i] = ((p[i] as u32 * (255 - a) + c[i] as u32 * a) / 255) as u8;
            }
            p[3] = (a + p[3] as u32 * (255 - a) / 255) as u8;
        }

        /// Text in the picker's font, its line's top at y; returns where it ends.
        pub fn txt(&mut self, x: i32, y: i32, size: usize, c: Rgb, s: &str) -> i32 {
            let f = &faces()[size];
            let mut pen = x;
            for ch in s.chars() {
                if matches!(ch, '\u{b7}' | '\u{2022}') {
                    let d = (f.line / 9).max(2);
                    self.rect(pen + f.g[0].0 - d / 2, y + f.line / 2 - d / 2, d, d, c);
                    pen += f.g[0].0 * 2;
                    continue;
                }
                let (adv, left, top, w, h, at) = f.g[gi(ch)];
                for row in 0..h {
                    for col in 0..w {
                        let a = ATLAS[at + row * w + col];
                        if a > 0 {
                            self.blend(pen + left + col as i32, y + top + row as i32, c, a as u32);
                        }
                    }
                }
                pen += adv;
            }
            pen
        }

        /// A rectangle with corners of radius `r`, smoothed, at opacity `alpha`.
        pub fn rrect(&mut self, x: i32, y: i32, w: i32, h: i32, r: i32, c: Rgb, alpha: u32) {
            let r = r.min(w / 2).min(h / 2).max(0);
            for row in 0..h {
                let dy = if row < r { r as f32 - row as f32 - 0.5 } else if row >= h - r { (row - (h - r)) as f32 + 0.5 } else { -1.0 };
                if dy < 0.0 {
                    self.hline(x, y + row, w, c, alpha);
                    continue;
                }
                let inset = r as f32 - (r as f32 * r as f32 - dy * dy).max(0.0).sqrt();
                let full = inset.ceil() as i32;
                let edge = ((full as f32 - inset) * alpha as f32) as u32;
                self.blend(x + full - 1, y + row, c, edge);
                self.blend(x + w - full, y + row, c, edge);
                self.hline(x + full, y + row, w - 2 * full, c, alpha);
            }
        }

        fn hline(&mut self, x: i32, y: i32, w: i32, c: Rgb, alpha: u32) {
            if y < 0 || y >= self.h as i32 {
                return;
            }
            if alpha >= 255 {
                let (x0, x1) = (x.clamp(0, self.w as i32) as usize, (x + w).clamp(0, self.w as i32) as usize);
                let row = y as usize * self.w;
                self.px[(row + x0) * 4..(row + x1) * 4].chunks_exact_mut(4).for_each(|p| {
                    p[..3].copy_from_slice(&c);
                    p[3] = 255;
                });
            } else {
                for i in x..x + w {
                    self.blend(i, y, c, alpha);
                }
            }
        }

        /// A smoothed circle outline `t` thick, at opacity `alpha`, inside the rows y0..y1.
        pub fn aring(&mut self, cx: f32, cy: f32, r: f32, t: f32, c: Rgb, alpha: u32, y0: i32, y1: i32) {
            let (top, bot) = (((cy - r - 1.0) as i32).max(y0), ((cy + r + 1.0) as i32).min(y1));
            for y in top..bot {
                let dy = y as f32 + 0.5 - cy;
                let span = (r + 1.0) * (r + 1.0) - dy * dy;
                if span < 0.0 {
                    continue;
                }
                let span = span.sqrt();
                let inner = (r - t - 1.0).max(0.0);
                let skip = if dy.abs() < inner { (inner * inner - dy * dy).sqrt() } else { 0.0 };
                for side in [-1.0f32, 1.0] {
                    let (a, b) = (cx + side * skip, cx + side * span);
                    let (lo, hi) = (a.min(b) as i32, a.max(b) as i32 + 1);
                    for x in lo..hi {
                        let dx = x as f32 + 0.5 - cx;
                        let d = ((dx * dx + dy * dy).sqrt() - (r - t / 2.0)).abs() - t / 2.0;
                        let cov = (0.5 - d).clamp(0.0, 1.0);
                        if cov > 0.0 {
                            self.blend(x, y, c, (cov * alpha as f32) as u32);
                        }
                    }
                }
            }
        }

        /// A smoothed dot (for lines drawn as a row of dots).
        pub fn dot(&mut self, cx: f32, cy: f32, r: f32, c: Rgb, alpha: u32) {
            for y in (cy - r - 1.0) as i32..=(cy + r + 1.0) as i32 {
                for x in (cx - r - 1.0) as i32..=(cx + r + 1.0) as i32 {
                    let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt() - r;
                    let cov = (0.5 - d).clamp(0.0, 1.0);
                    if cov > 0.0 {
                        self.blend(x, y, c, (cov * alpha as f32) as u32);
                    }
                }
            }
        }
    }

    /// (testing) The buffer as a 24-bit BMP file.
    pub fn bmp(path: &std::path::Path, s: &Surf) -> std::io::Result<()> {
        let row = (s.w * 3).div_ceil(4) * 4;
        let mut out = Vec::with_capacity(54 + row * s.h);
        out.extend(b"BM");
        out.extend(((54 + row * s.h) as u32).to_le_bytes());
        out.extend([0u8; 4]);
        out.extend(54u32.to_le_bytes());
        out.extend(40u32.to_le_bytes());
        out.extend((s.w as i32).to_le_bytes());
        out.extend((s.h as i32).to_le_bytes());
        out.extend([1, 0, 24, 0]);
        out.extend([0u8; 24]);
        for y in (0..s.h).rev() {
            let at = out.len();
            for p in s.px[y * s.w * 4..(y + 1) * s.w * 4].chunks_exact(4) {
                out.extend([p[2], p[1], p[0]]);
            }
            out.resize(at + row, 0);
        }
        std::fs::write(path, out)
    }
}

/// The Firmware Hub (https://thefirmwarehub.com) as a second source of firmwares, beside the
/// local folder.
///
/// The hub's rules for apps (https://thefirmwarehub.com/kb/#catalog, read 2026-12-12), and how
/// they are kept here:
/// - "Read catalog.json at most once a day, with a User-Agent that says who you are": the list is
///   kept in `<dir>/hub/catalog.json` with the time it was read (`catalog.fetched`), and read
///   again only when the HUB tab is opened or its refresh row is pressed and the copy is over 24 h
///   old (or there is none). The User-Agent is `fm1-brick-port/0.1`; nothing else is sent: no
///   name, no device id.
/// - "Don't read the pages, and download the packages from the makers' releases, not from the
///   hub": a package comes from its maker's GitHub release (`repo`, `tag`): first the release's
///   download address where the file's name there is known (`assetPkg`, when it is a plain name),
///   then GitHub's API by the asset's id (`asset`), then the release's asset list, taking the
///   .fwsc of the listed size.
/// - "install only a package whose sha256 matches the list": a download goes to a hidden temporary
///   file in the firmware folder and is renamed only if its size and sha256 are the list's.
/// - "never one marked chip: old on an FM-1 with the newer flash chip": this is an emulator, no
///   FM-1 is written to; the chip is shown with that warning.
/// - "drop what drops out of the list": a package downloaded here whose firmware the list no
///   longer has is marked withdrawn and not loaded any more (deleting it is the user's X).
/// - The credit, where the list is shown: "Firmware list: The Firmware Hub -
///   https://thefirmwarehub.com", CC BY 4.0, and what was changed (FM-1 only, texts cut to fit);
///   each firmware with its maker's name and repository.
///
/// Nothing here runs on the picker's thread but file reads of a few lines: the list is read and
/// parsed, and packages downloaded, on threads of their own, by a `curl` (or `wget`) process.
/// FM1_HUB_NET=0: no network use at all. FM1_HUB_URL: another address for the list (testing).
mod hub {
    use super::now_unix;
    use sha2::{Digest, Sha256};
    use std::{
        fs,
        path::{Path, PathBuf},
        process::{Command, Stdio},
        sync::{Arc, Mutex},
        thread,
        time::{Duration, Instant},
    };

    const AGENT: &str = "fm1-brick-port/0.1";
    const LIST: &str = "https://thefirmwarehub.com/catalog.json";
    const DAY: u64 = 24 * 3600;

    /// A firmware for the FM-1 on the hub's list.
    #[derive(Clone, Default)]
    pub struct Entry {
        pub id: String,
        pub name: String,
        pub author: String,
        pub kind: String,
        pub what: String,
        pub version: String,
        pub date: String,
        pub lic: Option<String>,
        pub chip: String,
        pub beta: bool,
        pub repo: String,
        pub site: String,
        pub tag: Option<String>,
        /// the release asset's id at GitHub
        pub asset: Option<String>,
        /// the hub's own path of the package (its file name is tried at the maker's release when
        /// the list has no `asset_pkg`)
        pub pkg: String,
        /// the hub's pattern (a regular expression) for the package's file name in the release
        pub asset_pkg: Option<String>,
        pub size: u64,
        pub sha256: String,
        pub link_only: bool,
        pub notice: String,
        pub stars: i64,
        pub installs: i64,
        /// (u3) the maker's card picture: its path in the maker's repository (fmhub.json
        /// `image`), the commit the hub read it at (fmhub `sha`), and the card's colour
        pub image: Option<String>,
        pub fmsha: String,
        pub color: Option<[u8; 3]>,
    }

    impl Entry {
        /// Why the package cannot be downloaded here, if it cannot.
        pub fn not_here(&self) -> Option<&'static str> {
            if self.link_only {
                Some("its maker gives it out on their own page only")
            } else if self.lic.is_none() {
                Some("no open licence is stated")
            } else if self.repo.is_empty() || self.tag.is_none() {
                Some("it has no release to download from")
            } else {
                None
            }
        }
    }

    pub struct Catalog {
        pub entries: Vec<Arc<Entry>>,
    }

    /// A package remembered as one of the hub's (`hub/installed.tsv`: sha256, id, version, file,
    /// 1 if downloaded here).
    pub struct Installed {
        pub sha: String,
        pub id: String,
        pub version: String,
        pub downloaded: bool,
    }

    #[derive(Default)]
    struct State {
        catalog: Option<Arc<Catalog>>,
        /// counts every change of the list
        gen: u64,
        /// when the list here was read from the hub (seconds since 1970; 0: there is none), and
        /// the hub's own date of it
        fetched: u64,
        updated: String,
        /// a thread reads the list
        busy: bool,
        /// what went wrong the last time, and when the hub was last tried
        error: String,
        tried: Option<Instant>,
        /// a download: its label, bytes so far, bytes in all
        download: Option<(String, u64, u64)>,
        cancel: bool,
        done: Option<Result<PathBuf, String>>,
    }

    /// For the picker's screen.
    pub struct View {
        pub status: String,
        pub busy: bool,
        /// the hub could not be reached the last time it was tried
        pub offline: bool,
        pub download: Option<(String, u64, u64)>,
        /// (u2) how old the list kept here is, in seconds (none: there is none)
        pub age: Option<u64>,
    }

    pub struct Hub {
        dir: PathBuf,
        state: Arc<Mutex<State>>,
        net: bool,
    }

    fn age(secs: u64) -> String {
        match secs {
            0..=3599 => "under an hour ago".into(),
            3600..=172_799 => format!("{} h ago", secs / 3600),
            _ => format!("{} days ago", secs / 86_400),
        }
    }

    impl Hub {
        /// The list kept here, if there is one, is read on a thread of its own.
        pub fn new(dir: PathBuf) -> Hub {
            let hub = Hub { dir, state: Arc::default(), net: std::env::var("FM1_HUB_NET").map_or(true, |v| v != "0") };
            let (dir, state) = (hub.dir.clone(), hub.state.clone());
            hub.state.lock().expect("hub").busy = true;
            let _ = thread::Builder::new().name("fm1-hub".into()).spawn(move || {
                let fetched = fs::read_to_string(dir.join("catalog.fetched")).ok().and_then(|t| t.trim().parse::<u64>().ok()).unwrap_or(0);
                let parsed = fs::read_to_string(dir.join("catalog.json")).ok().filter(|_| fetched > 0).map(|text| parse(&text));
                let mut s = state.lock().expect("hub");
                s.busy = false;
                match parsed {
                    Some(Ok((entries, updated))) => {
                        eprintln!("Hub: the list kept here has {} FM-1 firmwares, read {}", entries.len(), age(now_unix().saturating_sub(fetched)));
                        (s.catalog, s.fetched, s.updated) = (Some(Arc::new(Catalog { entries })), fetched, updated);
                    }
                    Some(Err(error)) => eprintln!("Hub: the list kept here cannot be read: {error}"),
                    None => eprintln!("Hub: no list kept here yet"),
                }
                s.gen += 1;
            });
            hub
        }

        /// (u3) Network use is allowed (FM1_HUB_NET is not 0), and where the hub's files are kept.
        pub fn net(&self) -> bool {
            self.net
        }

        pub fn dir(&self) -> &Path {
            &self.dir
        }

        pub fn catalog(&self) -> (Option<Arc<Catalog>>, u64) {
            let s = self.state.lock().expect("hub");
            (s.catalog.clone(), s.gen)
        }

        pub fn view(&self) -> View {
            let s = self.state.lock().expect("hub");
            let have = match s.fetched {
                0 => "No list here yet.".to_string(),
                t => format!("Read {} (the hub's of {}).", age(now_unix().saturating_sub(t)), s.updated),
            };
            let status = if s.busy {
                "Reading the list...".to_string()
            } else if !s.error.is_empty() {
                format!("OFFLINE: {} {have}", s.error)
            } else {
                have
            };
            let age = (s.fetched > 0).then(|| now_unix().saturating_sub(s.fetched));
            View { status, busy: s.busy, offline: !s.error.is_empty(), download: s.download.clone(), age }
        }

        /// Seconds until the hub may be read again (0: now).
        fn wait(&self) -> u64 {
            let s = self.state.lock().expect("hub");
            // (a clock set back: the copy counts as fresh until the clock has passed it)
            if s.fetched == 0 { 0 } else { (s.fetched + DAY).saturating_sub(now_unix().min(s.fetched + DAY)) }
        }

        /// The HUB tab was opened: read the list if there is none here or it is over a day old
        /// (and the hub was not tried in the last minute).
        pub fn open(&self) {
            if self.wait() == 0 {
                let _ = self.fetch();
            }
        }

        /// The refresh row: read the list again, if the hub's once a day allows it.
        pub fn refresh(&self) -> String {
            match self.wait() {
                0 => self.fetch().err().unwrap_or_else(|| "Reading the hub's list...".into()),
                wait => format!("The list was read {}. The hub asks for at most one read a day: next in {} h {} min.", age(DAY - wait), wait / 3600, wait % 3600 / 60),
            }
        }

        fn fetch(&self) -> Result<(), String> {
            let mut s = self.state.lock().expect("hub");
            if !self.net {
                s.error = "network use is off (FM1_HUB_NET=0).".into();
                s.gen += 1;
                return Err(s.error.clone());
            }
            if s.busy {
                return Err("The list is being read.".into());
            }
            if s.tried.is_some_and(|t| t.elapsed() < Duration::from_secs(60)) {
                return Err("The hub was tried under a minute ago. Try again in a moment.".into());
            }
            (s.busy, s.tried, s.gen) = (true, Some(Instant::now()), s.gen + 1);
            let (dir, state) = (self.dir.clone(), self.state.clone());
            let _ = thread::Builder::new().name("fm1-hub".into()).spawn(move || {
                let url = std::env::var("FM1_HUB_URL").unwrap_or_else(|_| LIST.into());
                let part = dir.join("catalog.json.part");
                let _ = fs::create_dir_all(&dir);
                let got = get(&url, &part, &[], &mut |_| true).and_then(|code| {
                    // (a file:// address, for testing, has no status)
                    if code != 200 && !(code == 0 && url.starts_with("file://")) {
                        return Err(format!("the hub answered {code}."));
                    }
                    let text = fs::read_to_string(&part).map_err(|e| e.to_string())?;
                    let parsed = parse(&text).map_err(|e| format!("the hub's list could not be read ({e})."))?;
                    fs::rename(&part, dir.join("catalog.json")).and_then(|_| fs::write(dir.join("catalog.fetched"), now_unix().to_string())).map_err(|e| e.to_string())?;
                    Ok(parsed)
                });
                let _ = fs::remove_file(&part);
                let mut s = state.lock().expect("hub");
                (s.busy, s.gen) = (false, s.gen + 1);
                match got {
                    Ok((entries, updated)) => {
                        eprintln!("Hub: list read from the hub: {} FM-1 firmwares, the hub's of {updated}", entries.len());
                        // (u3) the network is there again: pictures may be fetched again today
                        if fs::remove_file(dir.join("pics").join("offline")).is_ok() {
                            super::pics::forget_failed();
                        }
                        (s.catalog, s.fetched, s.updated) = (Some(Arc::new(Catalog { entries })), now_unix(), updated);
                        s.error.clear();
                    }
                    Err(error) => {
                        eprintln!("Hub: list not read: {error}");
                        s.error = error;
                    }
                }
            });
            Ok(())
        }

        fn installed_path(&self) -> PathBuf {
            self.dir.join("installed.tsv")
        }

        pub fn installed(&self) -> Vec<Installed> {
            read_installed(&self.installed_path())
        }

        pub fn remember(&self, sha: &str, id: &str, version: &str, file: &str, downloaded: bool) {
            remember(&self.dir, sha, id, version, file, downloaded);
        }

        pub fn forget(&self, sha: &str) {
            let path = self.installed_path();
            let kept: String = fs::read_to_string(&path).unwrap_or_default().lines().filter(|l| !l.starts_with(sha)).map(|l| format!("{l}\n")).collect();
            let _ = fs::write(path, kept);
        }

        /// Start downloading `entry`'s package into `fw_dir`.
        pub fn download(&self, entry: &Entry, fw_dir: &Path) -> Result<(), String> {
            if !self.net {
                return Err("OFFLINE: network use is off (FM1_HUB_NET=0).".into());
            }
            let mut s = self.state.lock().expect("hub");
            if s.download.is_some() {
                return Err("A download is on already.".into());
            }
            (s.download, s.cancel, s.done) = (Some((format!("{} {}", entry.name, entry.version), 0, entry.size)), false, None);
            let (entry, fw_dir, dir, state) = (entry.clone(), fw_dir.to_path_buf(), self.dir.clone(), self.state.clone());
            let _ = thread::Builder::new().name("fm1-get".into()).spawn(move || {
                let result = download(&entry, &fw_dir, &dir, &state);
                match &result {
                    Ok(path) => eprintln!("Hub: downloaded {} (size and sha256 as listed)", path.display()),
                    Err(error) => eprintln!("Hub: download of {} failed: {error}", entry.id),
                }
                let mut s = state.lock().expect("hub");
                (s.download, s.done) = (None, Some(result));
            });
            Ok(())
        }

        pub fn cancel(&self) {
            self.state.lock().expect("hub").cancel = true;
        }

        /// A download's end, once.
        pub fn take_done(&self) -> Option<Result<PathBuf, String>> {
            self.state.lock().expect("hub").done.take()
        }
    }

    fn read_installed(path: &Path) -> Vec<Installed> {
        fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let mut f = line.split('\t');
                let (sha, id, version, _file) = (f.next()?, f.next()?, f.next()?, f.next()?);
                Some(Installed { sha: sha.into(), id: id.into(), version: version.into(), downloaded: f.next() == Some("1") })
            })
            .collect()
    }

    fn remember(dir: &Path, sha: &str, id: &str, version: &str, file: &str, downloaded: bool) {
        let path = dir.join("installed.tsv");
        let _ = fs::create_dir_all(dir);
        let mut text: String = fs::read_to_string(&path).unwrap_or_default().lines().filter(|l| !l.starts_with(sha)).map(|l| format!("{l}\n")).collect();
        text += &format!("{sha}\t{id}\t{version}\t{file}\t{}\n", downloaded as u8);
        let _ = fs::write(path, text);
    }

    /// Why a request failed.
    enum Fail {
        Cancelled,
        /// no answer at all (no network, no such host, a timeout): no use trying other addresses
        Offline(String),
        Other(String),
    }

    /// GET `url` into the file `out` with curl (wget if there is no curl). `headers`: extra request
    /// headers. `progress` is given the file's size ten times a second; false from it stops the
    /// request. The HTTP status of the last answer (curl), or 200 for a wget that succeeded.
    fn fetch(url: &str, out: &Path, headers: &[&str], progress: &mut dyn FnMut(u64) -> bool) -> Result<(u16, String), Fail> {
        let head = out.with_extension("head");
        let mut curl = Command::new("curl");
        curl.args(["-sS", "-L", "--connect-timeout", "15", "--max-time", "600", "-A", AGENT, "-w", "%{http_code}", "-o"]).arg(out).arg("-D").arg(&head);
        for h in headers {
            curl.args(["-H", h]);
        }
        let mut wget = Command::new("wget");
        wget.args(["-q", "-T", "20", "-U", AGENT, "-O"]).arg(out);
        for h in headers {
            wget.arg(format!("--header={h}"));
        }
        let (mut child, is_curl) = match curl.arg(url).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
            Ok(child) => (child, true),
            Err(_) => match wget.arg(url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
                Ok(child) => (child, false),
                Err(_) => return Err(Fail::Other("neither curl nor wget is on this system.".into())),
            },
        };
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(error) => return Err(Fail::Other(error.to_string())),
            }
            if !progress(fs::metadata(out).map_or(0, |m| m.len())) {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_file(&head);
                return Err(Fail::Cancelled);
            }
            thread::sleep(Duration::from_millis(100));
        };
        let output = child.wait_with_output().map_err(|e| Fail::Other(e.to_string()))?;
        let heads = fs::read_to_string(&head).unwrap_or_default();
        let _ = fs::remove_file(&head);
        if !is_curl {
            return if status.success() { Ok((200, String::new())) } else { Err(Fail::Offline(format!("wget failed ({status})."))) };
        }
        if !status.success() {
            let said = String::from_utf8_lossy(&output.stderr).trim().replace('\n', " ");
            // curl: 5/6 cannot resolve, 7 cannot connect, 28 timed out, 35/60 TLS
            return Err(match status.code() {
                Some(5 | 6 | 7 | 28) => Fail::Offline(format!("no connection ({said}).")),
                _ => Fail::Other(format!("{said}.")),
            });
        }
        // (the headers of the last answer only: a redirect's come before)
        let last = heads.rsplit("\r\n\r\n").find(|block| !block.trim().is_empty()).unwrap_or("").to_string();
        Ok((String::from_utf8_lossy(&output.stdout).trim().parse().unwrap_or(0), last))
    }

    /// (u3) A maker's card picture: GET raw.githubusercontent.com/<repo>/HEAD/<path> into `out`,
    /// at most `most` bytes, with the same client and User-Agent as the rest (nothing else sent).
    pub fn get_picture(repo: &str, path: &str, out: &Path, most: u64) -> Result<(), String> {
        let url = format!("https://raw.githubusercontent.com/{repo}/HEAD/{}", path.split('/').map(segment).collect::<Vec<_>>().join("/"));
        match fetch(&url, out, &[], &mut |n| n <= most) {
            Ok((200, _)) => Ok(()),
            Ok((code, _)) => Err(format!("HTTP {code}")),
            Err(Fail::Cancelled) => Err(format!("over {most} bytes")),
            Err(Fail::Offline(e)) => Err(format!("offline: {e}")),
            Err(Fail::Other(e)) => Err(e),
        }
    }

    fn get(url: &str, out: &Path, headers: &[&str], progress: &mut dyn FnMut(u64) -> bool) -> Result<u16, String> {
        match fetch(url, out, headers, progress) {
            Ok((code, _)) => Ok(code),
            Err(Fail::Cancelled) => Err("cancelled.".into()),
            Err(Fail::Offline(error) | Fail::Other(error)) => Err(error),
        }
    }

    /// A path segment of a URL: everything but letters, digits and -._~ as %XX.
    fn segment(s: &str) -> String {
        s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
    }

    /// The one file name a pattern of the hub's (`assetPkg`) stands for, if it is a plain name:
    /// letters, digits, `-`, `_`, spaces and escaped dots (`FM1_DX747\.fwsc`). None for a real
    /// pattern (`hortator-[\d.]+\.fwsc`): the name is then found by GitHub's API.
    fn literal(pattern: &str) -> Option<String> {
        let mut out = String::new();
        let mut chars = pattern.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => match chars.next() {
                    Some(n @ ('.' | '-' | '_')) => out.push(n),
                    _ => return None,
                },
                c if c.is_ascii_alphanumeric() || "-_ ".contains(c) => out.push(c),
                _ => return None,
            }
        }
        (!out.is_empty()).then_some(out)
    }

    /// GitHub's "too many requests" answer: when it lets this address in again.
    fn rate_limited(code: u16, heads: &str) -> Option<String> {
        let field = |name: &str| heads.lines().find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case(name)).map(|(_, v)| v.trim().to_string()));
        if !(code == 429 || code == 403 && field("x-ratelimit-remaining").as_deref() == Some("0")) {
            return None;
        }
        let mins = field("x-ratelimit-reset").and_then(|t| t.parse::<u64>().ok()).map(|t| t.saturating_sub(now_unix()) / 60 + 1);
        Some(match mins {
            Some(m) => format!("GitHub lets this network address download no more for now (its limit for anonymous use): try again in {m} min."),
            None => "GitHub lets this network address download no more for now: try again later.".into(),
        })
    }

    fn download(e: &Entry, fw_dir: &Path, dir: &Path, state: &Mutex<State>) -> Result<PathBuf, String> {
        let (repo, tag) = (e.repo.as_str(), e.tag.clone().unwrap_or_default());
        // (hidden: the picker's list leaves out files whose names start with a dot)
        let part = fw_dir.join(format!(".fm1-get-{}.part", segment(&e.id)));
        let listing = fw_dir.join(format!(".fm1-get-{}.list", segment(&e.id)));
        let clean = || {
            let _ = fs::remove_file(&part);
            let _ = fs::remove_file(&listing);
        };
        let mut progress = |got: u64| {
            let mut s = state.lock().expect("hub");
            if let Some(d) = s.download.as_mut() {
                d.1 = got.min(d.2);
            }
            !s.cancel
        };
        let api = ["Accept: application/octet-stream", "X-GitHub-Api-Version: 2022-11-28"];
        let mut why = String::new();
        for step in 0..3 {
            let (url, headers): (String, &[&str]) = match step {
                // the release's own download address (no API, so no hourly limit), where the file's
                // name there is known: the hub's pattern for it if that is a plain name; without
                // a pattern, the hub's own file name on the chance that the maker's is the same
                0 => match e.asset_pkg.as_deref().map_or_else(|| e.pkg.rsplit('/').next().map(str::to_string), literal) {
                    Some(name) if !name.is_empty() => (format!("https://github.com/{repo}/releases/download/{}/{}", segment(&tag), segment(&name)), &[]),
                    _ => continue,
                },
                // GitHub's API: the asset the hub names
                1 => match e.asset.as_deref().and_then(|a| a.split_whitespace().next()).filter(|id| id.bytes().all(|b| b.is_ascii_digit())) {
                    Some(id) => (format!("https://api.github.com/repos/{repo}/releases/assets/{id}"), &api),
                    None => continue,
                },
                // the release's list of assets: the .fwsc of the listed size
                _ => {
                    let url = format!("https://api.github.com/repos/{repo}/releases/tags/{}", segment(&tag));
                    match fetch(&url, &listing, &["Accept: application/vnd.github+json"], &mut progress) {
                        Ok((200, _)) => {}
                        Ok((code, heads)) => {
                            clean();
                            return Err(rate_limited(code, &heads).unwrap_or(format!("Not downloaded: {why}; the release's list: HTTP {code}.")));
                        }
                        Err(Fail::Cancelled) => break,
                        Err(Fail::Offline(error) | Fail::Other(error)) => {
                            clean();
                            return Err(format!("Not downloaded: {error}"));
                        }
                    }
                    let text = fs::read_to_string(&listing).unwrap_or_default();
                    let found = super::hub::Json::parse(&text).ok().and_then(|j| {
                        j.get("assets")?.arr()?.iter().find_map(|a| {
                            let (name, url) = (a.get("name")?.str()?, a.get("browser_download_url")?.str()?);
                            (a.get("size")?.num()? as u64 == e.size && name.to_lowercase().ends_with(".fwsc") && url.starts_with("https://github.com/")).then(|| url.to_string())
                        })
                    });
                    match found {
                        Some(url) => (url, &[]),
                        None => {
                            clean();
                            return Err(format!("Not downloaded: the release {tag} of {repo} has no .fwsc of {} bytes.", e.size));
                        }
                    }
                }
            };
            match fetch(&url, &part, headers, &mut progress) {
                Ok((200, _)) => {
                    let bytes = fs::read(&part).unwrap_or_default();
                    let sha = format!("{:x}", Sha256::digest(&bytes));
                    if bytes.len() as u64 == e.size && sha == e.sha256 {
                        let _ = fs::remove_file(&listing);
                        let safe = |s: &str| s.chars().filter(|c| c.is_ascii_alphanumeric() || " -_.+".contains(*c)).collect::<String>().trim().to_string();
                        let name = match safe(&e.name) {
                            n if n.is_empty() => safe(&e.id),
                            n => n,
                        };
                        let to = fw_dir.join(format!("{name} {}.fwsc", safe(&e.version)));
                        fs::rename(&part, &to).map_err(|error| {
                            clean();
                            format!("Not installed: {error}")
                        })?;
                        remember(dir, &sha, &e.id, &e.version, &to.file_name().unwrap_or_default().to_string_lossy(), true);
                        return Ok(to);
                    }
                    why = format!("a file of {} bytes whose sha256 is not the list's", bytes.len());
                    eprintln!("Hub: {url}: {why}");
                }
                Ok((code, heads)) => {
                    if let Some(limit) = rate_limited(code, &heads) {
                        clean();
                        return Err(limit);
                    }
                    why = format!("HTTP {code}");
                    eprintln!("Hub: {url}: {why}");
                }
                Err(Fail::Cancelled) => break,
                Err(Fail::Offline(error)) => {
                    clean();
                    return Err(format!("OFFLINE: {error}"));
                }
                Err(Fail::Other(error)) => {
                    why = error;
                    eprintln!("Hub: {url}: {why}");
                }
            }
        }
        clean();
        if state.lock().expect("hub").cancel {
            return Err("Download cancelled. Nothing was kept.".into());
        }
        Err(format!("Not installed: {why}. Nothing was kept."))
    }

    /// The hub's list: its FM-1 firmwares, and its own date.
    fn parse(text: &str) -> Result<(Vec<Arc<Entry>>, String), String> {
        let json = Json::parse(text)?;
        let list = json.get("firmwares").and_then(Json::arr).ok_or("no firmwares in it")?;
        let s = |e: &Json, k: &str| e.get(k).and_then(Json::str).unwrap_or("").replace('\u{2026}', "...");
        let opt = |e: &Json, k: &str| e.get(k).and_then(Json::str).filter(|v| !v.is_empty()).map(str::to_string);
        let n = |e: &Json, k: &str| e.get(k).and_then(Json::num).unwrap_or(0.0);
        let flag = |e: &Json, k: &str| matches!(e.get(k), Some(Json::Bool(true)));
        let mut entries = Vec::new();
        for e in list {
            let fm1 = e.get("devices").and_then(Json::arr).is_some_and(|d| d.iter().any(|d| d.str() == Some("m-vave-fm-1")));
            let entry = Entry {
                id: s(e, "id"),
                name: s(e, "name"),
                author: s(e, "author"),
                // (a word, or a list of them)
                kind: match e.get("kind") {
                    Some(Json::Arr(kinds)) => kinds.iter().filter_map(Json::str).collect::<Vec<_>>().join("/"),
                    _ => s(e, "kind"),
                },
                what: s(e, "what"),
                version: s(e, "version"),
                date: s(e, "date"),
                lic: opt(e, "lic"),
                chip: s(e, "chip"),
                beta: flag(e, "beta"),
                repo: s(e, "repo"),
                site: s(e, "site"),
                tag: opt(e, "tag"),
                asset: opt(e, "asset"),
                pkg: s(e, "pkg"),
                asset_pkg: opt(e, "assetPkg"),
                size: n(e, "size") as u64,
                sha256: s(e, "sha256").to_lowercase(),
                link_only: flag(e, "linkOnly"),
                notice: s(e, "notice"),
                stars: n(e, "stars") as i64,
                installs: n(e, "installs") as i64,
                image: e.get("fmhub").and_then(|f| f.get("data")).and_then(|d| d.get("image")).and_then(Json::str).filter(|p| !p.is_empty() && !p.contains("..") && !p.starts_with('/') && p.len() < 200 && p.bytes().all(|b| b.is_ascii_graphic())).map(str::to_string),
                fmsha: e.get("fmhub").and_then(|f| f.get("sha")).and_then(Json::str).filter(|s| s.len() <= 40 && s.bytes().all(|b| b.is_ascii_hexdigit())).unwrap_or("").to_string(),
                color: opt(e, "color").and_then(|c| {
                    let h = c.strip_prefix('#')?;
                    let v = u32::from_str_radix(h, 16).ok().filter(|_| h.len() == 6)?;
                    Some([(v >> 16) as u8, (v >> 8) as u8, v as u8])
                }),
            };
            // (an entry without what makes it usable here is left out)
            let hex = entry.sha256.len() == 64 && entry.sha256.bytes().all(|b| b.is_ascii_hexdigit());
            let repo_ok = entry.repo.split('/').count() == 2 && entry.repo.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./".contains(&b)) && !entry.repo.contains("..");
            if fm1 && !entry.id.is_empty() && !entry.name.is_empty() && hex && entry.size > 0 {
                entries.push(Arc::new(Entry { repo: if repo_ok { entry.repo.clone() } else { String::new() }, ..entry }));
            }
        }
        if entries.is_empty() {
            return Err("no FM-1 firmware in it".into());
        }
        Ok((entries, s(&json, "updated")))
    }

    /// JSON, as much of it as the hub's list and GitHub's answers need (the port has no JSON
    /// crate among its dependencies, and its build is `--locked`).
    pub enum Json {
        Null,
        Bool(bool),
        Num(f64),
        Str(String),
        Arr(Vec<Json>),
        Obj(Vec<(String, Json)>),
    }

    impl Json {
        pub fn parse(text: &str) -> Result<Json, String> {
            let mut p = Parser { b: text.as_bytes(), at: 0 };
            let value = p.value(0)?;
            p.space();
            if p.at != p.b.len() {
                return Err(format!("JSON: text after the value at byte {}", p.at));
            }
            Ok(value)
        }
        pub fn get(&self, key: &str) -> Option<&Json> {
            match self {
                Json::Obj(fields) => fields.iter().find(|f| f.0 == key).map(|f| &f.1),
                _ => None,
            }
        }
        pub fn str(&self) -> Option<&str> {
            match self {
                Json::Str(s) => Some(s),
                _ => None,
            }
        }
        pub fn num(&self) -> Option<f64> {
            match self {
                Json::Num(n) => Some(*n),
                _ => None,
            }
        }
        pub fn arr(&self) -> Option<&Vec<Json>> {
            match self {
                Json::Arr(a) => Some(a),
                _ => None,
            }
        }
    }

    struct Parser<'a> {
        b: &'a [u8],
        at: usize,
    }

    impl Parser<'_> {
        fn space(&mut self) {
            while self.b.get(self.at).is_some_and(|c| c.is_ascii_whitespace()) {
                self.at += 1;
            }
        }
        fn err<T>(&self, what: &str) -> Result<T, String> {
            Err(format!("JSON: {what} at byte {}", self.at))
        }
        fn word(&mut self, word: &str, value: Json) -> Result<Json, String> {
            if self.b[self.at..].starts_with(word.as_bytes()) {
                self.at += word.len();
                Ok(value)
            } else {
                self.err("unknown word")
            }
        }
        fn value(&mut self, depth: usize) -> Result<Json, String> {
            if depth > 64 {
                return self.err("nested too deep");
            }
            self.space();
            match self.b.get(self.at).copied() {
                None => self.err("ends early"),
                Some(b'n') => self.word("null", Json::Null),
                Some(b't') => self.word("true", Json::Bool(true)),
                Some(b'f') => self.word("false", Json::Bool(false)),
                Some(b'"') => Ok(Json::Str(self.string()?)),
                Some(b'[') => {
                    self.at += 1;
                    let mut items = Vec::new();
                    loop {
                        self.space();
                        if self.b.get(self.at) == Some(&b']') {
                            self.at += 1;
                            return Ok(Json::Arr(items));
                        }
                        if !items.is_empty() {
                            if self.b.get(self.at) != Some(&b',') {
                                return self.err("no comma in a list");
                            }
                            self.at += 1;
                        }
                        items.push(self.value(depth + 1)?);
                    }
                }
                Some(b'{') => {
                    self.at += 1;
                    let mut fields = Vec::new();
                    loop {
                        self.space();
                        if self.b.get(self.at) == Some(&b'}') {
                            self.at += 1;
                            return Ok(Json::Obj(fields));
                        }
                        if !fields.is_empty() {
                            if self.b.get(self.at) != Some(&b',') {
                                return self.err("no comma in an object");
                            }
                            self.at += 1;
                            self.space();
                        }
                        if self.b.get(self.at) != Some(&b'"') {
                            return self.err("no name in an object");
                        }
                        let key = self.string()?;
                        self.space();
                        if self.b.get(self.at) != Some(&b':') {
                            return self.err("no colon in an object");
                        }
                        self.at += 1;
                        fields.push((key, self.value(depth + 1)?));
                    }
                }
                Some(_) => {
                    let from = self.at;
                    while self.b.get(self.at).is_some_and(|c| c.is_ascii_digit() || b"+-.eE".contains(c)) {
                        self.at += 1;
                    }
                    match std::str::from_utf8(&self.b[from..self.at]).ok().and_then(|t| t.parse::<f64>().ok()) {
                        Some(n) => Ok(Json::Num(n)),
                        None => self.err("not a value"),
                    }
                }
            }
        }
        fn hex4(&mut self) -> Result<u32, String> {
            let digits = self.b.get(self.at..self.at + 4).and_then(|d| std::str::from_utf8(d).ok()).and_then(|d| u32::from_str_radix(d, 16).ok());
            match digits {
                Some(n) => {
                    self.at += 4;
                    Ok(n)
                }
                None => self.err("bad \\u"),
            }
        }
        fn string(&mut self) -> Result<String, String> {
            self.at += 1;
            let mut out: Vec<u8> = Vec::new();
            loop {
                let from = self.at;
                while self.b.get(self.at).is_some_and(|&c| c != b'"' && c != b'\\') {
                    self.at += 1;
                }
                out.extend(&self.b[from..self.at]);
                match self.b.get(self.at).copied() {
                    None => return self.err("a string ends early"),
                    Some(b'"') => {
                        self.at += 1;
                        return String::from_utf8(out).or_else(|_| self.err("a string is not UTF-8"));
                    }
                    Some(_) => {
                        self.at += 1;
                        let c = self.b.get(self.at).copied().unwrap_or(0);
                        self.at += 1;
                        let ch = match c {
                            b'n' => '\n',
                            b't' => '\t',
                            b'r' => '\r',
                            b'b' => '\u{8}',
                            b'f' => '\u{c}',
                            b'u' => {
                                let mut n = self.hex4()?;
                                // (two \u for a character past U+FFFF)
                                if (0xd800..0xdc00).contains(&n) && self.b[self.at..].starts_with(b"\\u") {
                                    self.at += 2;
                                    let low = self.hex4()?;
                                    n = 0x10000 + ((n - 0xd800) << 10) + (low.wrapping_sub(0xdc00) & 0x3ff);
                                }
                                char::from_u32(n).unwrap_or('?')
                            }
                            b'"' | b'\\' | b'/' => c as char,
                            _ => return self.err("bad escape"),
                        };
                        out.extend(ch.encode_utf8(&mut [0; 4]).as_bytes());
                    }
                }
            }
        }
    }
}

/// (u6) What FM-1 plays also goes to a computer on the USB-C port: FM-1.sh makes the Brick a USB
/// audio device (Linux's UAC2 gadget, 44.1 kHz, 16 bit, stereo, next to the MIDI one), and the
/// computer sees "FM-1 Brick" as an audio input to record from. The same samples queued for the
/// Brick's own audio are copied into a ring here (a no-op until the device is there); a thread
/// of its own feeds them to `aplay` on the gadget's sound card, whose pace the computer sets.
/// The ring holds at most ~120 ms: when the computer falls behind, the oldest samples go, so the
/// emulator thread never waits and the Brick's own audio is unchanged. FM1_USB_AUDIO=0: off.
mod usbaudio {
    use std::{
        collections::VecDeque,
        io::Write,
        process::{Command, Stdio},
        sync::{
            atomic::{AtomicBool, AtomicU64, Ordering},
            Condvar, Mutex,
        },
        thread,
        time::Duration,
    };

    /// 120 ms of 44.1 kHz stereo
    const CAP: usize = 44_100 * 2 * 120 / 1000;
    static ON: AtomicBool = AtomicBool::new(false);
    static DROPPED: AtomicU64 = AtomicU64::new(0);
    static RING: Mutex<VecDeque<i16>> = Mutex::new(VecDeque::new());
    static READY: Condvar = Condvar::new();

    /// The gadget's sound card (f_uac2 calls it "UAC2Gadget"), if there is one.
    fn card() -> Option<String> {
        let cards = std::fs::read_to_string("/proc/asound/cards").ok()?;
        cards.lines().filter_map(|l| l.split_once('[')).map(|(_, rest)| rest.split(']').next().unwrap_or("").trim().to_string()).find(|id| id.starts_with("UAC2"))
    }

    pub fn push(samples: &[i16]) {
        if !ON.load(Ordering::Relaxed) || samples.is_empty() {
            return;
        }
        if let Ok(mut ring) = RING.lock() {
            ring.extend(samples.iter().copied());
            if ring.len() > CAP {
                // (whole frames)
                let over = (ring.len() - CAP + 1) & !1;
                ring.drain(..over);
                DROPPED.fetch_add(over as u64 / 2, Ordering::Relaxed);
            }
            READY.notify_one();
        }
    }

    pub fn start() {
        if std::env::var("FM1_USB_AUDIO").is_ok_and(|v| v == "0") {
            return;
        }
        let _ = thread::Builder::new().name("fm1-usbaudio".into()).spawn(|| {
        // (an aplay that ends within 5 s, as with no computer recording, is started again quietly)
        let mut quiet = false;
        loop {
            let Some(id) = card() else {
                thread::sleep(Duration::from_secs(2));
                continue;
            };
            let child = Command::new("aplay")
                .args(["-q", "-D", &format!("hw:CARD={id},DEV=0"), "-t", "raw", "-f", "S16_LE", "-r", "44100", "-c", "2", "-B", "60000"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            let mut child = match child {
                Ok(child) => child,
                Err(error) => {
                    eprintln!("USB audio: aplay: {error}; not used");
                    return;
                }
            };
            if !quiet {
                eprintln!("USB audio: what FM-1 plays goes to the computer too (sound card {id})");
            }
            let began = std::time::Instant::now();
            let mut pipe = child.stdin.take().expect("piped");
            ON.store(true, Ordering::Relaxed);
            let mut buf: Vec<u8> = Vec::with_capacity(CAP * 2);
            loop {
                buf.clear();
                if let Ok(mut ring) = RING.lock() {
                    while ring.is_empty() {
                        ring = match READY.wait_timeout(ring, Duration::from_millis(200)) {
                            Ok((r, _)) => r,
                            Err(_) => return,
                        };
                        // (nothing played for a while: silence keeps the computer's input going)
                        if ring.is_empty() {
                            ring.extend(std::iter::repeat(0i16).take(44_100 * 2 / 20));
                        }
                    }
                    for v in ring.drain(..) {
                        buf.extend_from_slice(&v.to_le_bytes());
                    }
                }
                if pipe.write_all(&buf).is_err() {
                    break;
                }
            }
            ON.store(false, Ordering::Relaxed);
            let _ = child.kill();
            let _ = child.wait();
            let short = began.elapsed() < Duration::from_secs(5);
            if !(quiet && short) {
                eprintln!("USB audio: aplay ended ({} frames dropped so far); started again", DROPPED.load(Ordering::Relaxed));
            }
            quiet = short;
            // (it ends, too, when the computer starts or stops recording: soon again, so that
            // little of what is played then is lost)
            thread::sleep(Duration::from_millis(250));
        }
        });
    }
}

/// A USB MIDI keyboard plugged into the device plays the firmware: its raw MIDI device
/// (/dev/snd/midiC*D*, as ALSA's rawmidi gives every class-compliant USB MIDI device; no library
/// is needed to read one) is read on a thread of its own. As fm1-map's "Generic keyboard" profile
/// does: notes play the panel's keys (F3 is note 53; notes outside F3..G5 move by octaves onto
/// them), with their velocity; everything else goes to the firmware's MIDI IN jack as it is.
/// FM1_MIDI=midi: the notes go to the MIDI IN jack too; FM1_MIDI=0: off. FM1_MIDI_DEV=<path>:
/// that file instead of the devices found (testing: a FIFO). Devices are looked for every 2 s, so
/// one plugged in later is found; nothing is sent to the device, and nothing reaches a firmware
/// that is not running in view.
mod midi {
    use super::{Action, Cmd};
    use std::{
        io::Read,
        sync::{mpsc, Mutex},
        thread,
        time::Duration,
    };

    /// The running firmware's command channel.
    static TARGET: Mutex<Option<mpsc::Sender<Cmd>>> = Mutex::new(None);
    /// The devices being read.
    static OPEN: Mutex<Vec<String>> = Mutex::new(Vec::new());

    pub struct Attach;

    impl Attach {
        pub fn to(commands: &mpsc::Sender<Cmd>) -> Attach {
            if let Ok(mut target) = TARGET.lock() {
                *target = Some(commands.clone());
            }
            Attach
        }
    }

    impl Drop for Attach {
        fn drop(&mut self) {
            if let Ok(mut target) = TARGET.lock() {
                *target = None;
            }
        }
    }

    fn send(actions: &[Action]) {
        if let Ok(target) = TARGET.lock() {
            if let Some(tx) = target.as_ref() {
                for action in actions {
                    let _ = tx.send(Cmd::Action(action.clone()));
                }
            }
        }
    }

    pub fn start() {
        let mode = std::env::var("FM1_MIDI").unwrap_or_default();
        if mode == "0" {
            return;
        }
        let raw = mode == "midi";
        let fixed = std::env::var("FM1_MIDI_DEV").ok();
        let _ = thread::Builder::new().name("fm1-midi".into()).spawn(move || loop {
            let found: Vec<String> = match &fixed {
                Some(path) => vec![path.clone()],
                None => std::fs::read_dir("/dev/snd").map_or(Vec::new(), |dir| dir.flatten().map(|e| e.path().to_string_lossy().into_owned()).filter(|p| p.rsplit('/').next().is_some_and(|n| n.starts_with("midiC"))).collect()),
            };
            for path in found {
                let new = OPEN.lock().map(|mut open| !open.contains(&path) && { open.push(path.clone()); true }).unwrap_or(false);
                if new {
                    let _ = thread::Builder::new().name("fm1-midi-in".into()).spawn(move || {
                        match std::fs::File::open(&path) {
                            Ok(file) => {
                                eprintln!("MIDI: reading {path} ({})", if raw { "to the firmware's MIDI IN" } else { "notes as the panel's keys" });
                                read(file, raw);
                                eprintln!("MIDI: {path} closed");
                            }
                            Err(error) => eprintln!("MIDI: {path}: {error}"),
                        }
                        // (looked at again in 10 s: unplugged and plugged in again)
                        thread::sleep(Duration::from_secs(10));
                        if let Ok(mut open) = OPEN.lock() {
                            open.retain(|p| *p != path);
                        }
                    });
                }
            }
            thread::sleep(Duration::from_secs(2));
        });
    }

    fn read(mut file: std::fs::File, raw: bool) {
        let mut buf = [0u8; 256];
        // a message being put together: its status byte, its data so far
        let (mut status, mut data, mut sysex) = (0u8, Vec::<u8>::new(), false);
        loop {
            let n = match file.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            if raw {
                let bytes: Vec<Action> = buf[..n].iter().map(|&b| Action::Midi { b }).collect();
                send(&bytes);
                continue;
            }
            for &b in &buf[..n] {
                match b {
                    // real-time bytes come between any two others
                    0xf8..=0xff => send(&[Action::Midi { b }]),
                    0xf0 => (sysex, status) = (true, 0),
                    0xf7 => sysex = false,
                    0x80..=0xef | 0xf1..=0xf6 => {
                        (sysex, status) = (false, b);
                        data.clear();
                    }
                    _ if sysex || status == 0 => {}
                    _ => {
                        data.push(b);
                        let want = match status & 0xf0 {
                            0xc0 | 0xd0 => 1,
                            0xf0 => if status == 0xf2 { 2 } else { 1 },
                            _ => 2,
                        };
                        if data.len() < want {
                            continue;
                        }
                        let (kind, d0, d1) = (status & 0xf0, data[0], data.get(1).copied().unwrap_or(0));
                        if kind == 0x90 || kind == 0x80 {
                            // the note on the panel's 27 keys, F3 (53) to G5 (79)
                            let mut note = d0 as i32;
                            while note < 53 {
                                note += 12;
                            }
                            while note > 79 {
                                note -= 12;
                            }
                            let id = (14 + note - 53) as u8;
                            if kind == 0x90 && d1 > 0 {
                                // (and the velocity the controller's own buttons play at, as it was)
                                send(&[Action::KeyVel { vel: d1 }, Action::Key { id, down: true }, Action::KeyVel { vel: 100 }]);
                            } else {
                                send(&[Action::Key { id, down: false }]);
                            }
                        } else {
                            let mut bytes = vec![Action::Midi { b: status }];
                            bytes.extend(data.iter().map(|&b| Action::Midi { b }));
                            send(&bytes);
                        }
                        data.clear();
                        if status >= 0xf0 {
                            status = 0;
                        }
                    }
                }
            }
        }
    }
}

/// (deep12) Warm lists (docs/changes-from-upstream.md): what a firmware's session built and compiled,
/// kept in `saves/<package sha256>.warm` and built and compiled ahead the next time it boots behind
/// the picker (once ready, before the park). The core makes the list and applies it
/// (`fm1_core::warm`, `Machine::warm_record`, `warm_take`, `warm_apply`); here it is read at load,
/// applied, and merged and written at a clean end (`fm1_soc::warm`). FM1_WARM=0: off (nothing
/// applied, recorded or written); FM1_WARM_CAP: entries kept (default 60000).
mod warm {
    use fm1_soc::machine::Machine;
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    pub struct Warm {
        path: PathBuf,
        key: String,
        on: bool,
        /// the file as read (None: none, or not usable)
        old: Option<fm1_soc::warm::List>,
        /// what the session left to `apply`, applied
        applied: bool,
        /// at the choice: `Machine::jit_churn`, `fm1_soc::warm::install_stats`
        churn: [u64; 7],
        installs: [u64; 3],
    }

    impl Warm {
        /// The list of the firmware whose package has this sha256, as read now.
        pub fn open(saves: &Path, sha: &str) -> Warm {
            let path = saves.join(format!("{sha}.warm"));
            let on = fm1_soc::warm::enabled();
            let old = if !on {
                eprintln!("Warm list: off (FM1_WARM=0)");
                None
            } else {
                let t = Instant::now();
                match fm1_soc::warm::load(&path, sha) {
                    Ok(Some(l)) => {
                        eprintln!("Warm list: {} entries from {} sessions read in {:.1} ms", l.entries.len(), l.sessions, t.elapsed().as_secs_f64() * 1000.0);
                        Some(l)
                    }
                    Ok(None) => {
                        eprintln!("Warm list: none yet");
                        None
                    }
                    Err(why) => {
                        eprintln!("Warm list ignored: {why}");
                        None
                    }
                }
            };
            Warm { path, key: sha.to_string(), on, old, applied: false, churn: [0; 7], installs: [0; 3] }
        }

        /// Record the machine's builds and compiles from now on.
        pub fn record(&self, machine: &mut Machine) {
            machine.warm_record(self.on);
        }

        pub fn not_applied(&mut self, name: &str, why: &str) {
            if let Some(l) = &self.old {
                eprintln!("Warm list: {name}: {} entries not applied ({why})", l.entries.len());
            }
        }

        /// Build and compile the list ahead, in parts of 512 entries, until `cancel` says stop.
        pub fn apply(&mut self, machine: &mut Machine, name: &str, cancel: &dyn Fn() -> bool) {
            let Some(l) = &self.old else { return };
            let list = l.entries();
            let t = Instant::now();
            let mut st = fm1_soc::warm::Stats::default();
            let mut bus = "none";
            let mut done = 0;
            for part in list.chunks(512) {
                if cancel() {
                    break;
                }
                let (s, b) = machine.warm_apply(part);
                st.add(&s);
                bus = b;
                done += part.len();
            }
            self.applied = true;
            eprintln!(
                "Warm list applied: {name}: {done} of {} entries in {:.0} ms{}: {} blocks built and {} units compiled ahead, {} there already, {} skipped (RAM bytes changed), {} skipped (place taken), {} compiled from other inputs than recorded, {} not applicable; core 1 for {bus}",
                list.len(), t.elapsed().as_secs_f64() * 1000.0, if done < list.len() { " (chosen meanwhile: stopped)" } else { "" },
                st.built, st.compiled, st.already, st.changed, st.taken, st.differs, st.other,
            );
        }

        /// The firmware is chosen: counts from here on.
        pub fn at_choice(&mut self, machine: &Machine) {
            self.churn = machine.jit_churn();
            self.installs = fm1_soc::warm::install_stats();
        }

        /// At a clean end: what was new in the session, then the list merged and written.
        pub fn finish(&mut self, machine: &mut Machine, name: &str) {
            let (c, c0) = (machine.jit_churn(), self.churn);
            let (i, i0) = (fm1_soc::warm::install_stats(), self.installs);
            eprintln!(
                "Warm list: {name}: since the choice {} blocks built ({} instructions decoded, {:.0} ms) and {} bodies compiled ({:.0} ms); {} units taken from the compiles ahead, {} compiled afresh instead ({} hint registers differed, {} inputs differed); compiled code dropped {} times; list {}",
                c[4] - c0[4], c[6] - c0[6], (c[5] - c0[5]) as f64 / 1e6, c[0] - c0[0], (c[1] - c0[1]) as f64 / 1e6,
                i[0] - i0[0], i[1] + i[2] - i0[1] - i0[2], i[1] - i0[1], i[2] - i0[2], c[2] - c0[2],
                if self.applied { "applied" } else { "not applied" },
            );
            if !self.on {
                return;
            }
            let new = machine.warm_take();
            let cap = std::env::var("FM1_WARM_CAP").ok().and_then(|v| v.parse().ok()).unwrap_or(60_000);
            let t = Instant::now();
            match fm1_soc::warm::save(&self.path, &self.key, self.old.as_ref(), &new, cap) {
                Ok(s) => eprintln!(
                    "Warm list written: {name}: {} entries ({} new from this session's {}, {} dropped), {} bytes, in {:.1} ms",
                    s.entries, s.new, new.len(), s.dropped, s.bytes, t.elapsed().as_secs_f64() * 1000.0,
                ),
                Err(why) => eprintln!("Warm list not written: {why}"),
            }
        }
    }
}

/// (M2c) The sound of one report window (interleaved stereo i16): mean level, peak and note
/// onsets on a 1 ms envelope (44 frames), the rule of harness/e2-check.py.
#[derive(Default)]
struct AudioLevel {
    sumsq: f64,
    n: u64,
    peak: u16,
    acc: f64,
    accn: u32,
    env: [f64; 3],
    envn: u64,
    last_onset: u64,
    onsets: u32,
}

impl AudioLevel {
    fn add(&mut self, s: &[i16]) {
        for &v in s {
            let x = v as f64;
            self.sumsq += x * x;
            self.n += 1;
            self.peak = self.peak.max(v.unsigned_abs());
            self.acc += x * x;
            self.accn += 1;
            if self.accn == 88 {
                let e = self.acc / 88.0;
                let db = if e > 0.0 { 10.0 * (e / (32768.0 * 32768.0)).log10() } else { -120.0 };
                let before = self.env.iter().cloned().fold(f64::MIN, f64::max);
                if self.envn >= 3 && db - before >= 12.0 && db > -60.0 && self.envn - self.last_onset > 20 {
                    self.onsets += 1;
                    self.last_onset = self.envn;
                }
                self.env = [self.env[1], self.env[2], db];
                self.envn += 1;
                self.acc = 0.0;
                self.accn = 0;
            }
        }
    }
    fn line(&self) -> String {
        let db = |v: f64| if v > 0.0 { format!("{:.1}", 10.0 * (v / (32768.0 * 32768.0)).log10()) } else { "-inf".into() };
        let rms = if self.n > 0 { self.sumsq / self.n as f64 } else { 0.0 };
        let pk = self.peak as f64;
        format!("Audio level: {} dBFS mean, {} dBFS peak, {} note onsets, {} samples", db(rms), db(pk * pk), self.onsets, self.n)
    }
    fn reset(&mut self) {
        let (env, envn, last) = (self.env, self.envn, self.last_onset);
        *self = AudioLevel { env, envn, last_onset: last, ..AudioLevel::default() };
    }
}

/// (u1) The inputs SDL's game controller does not give: F1 and F2 (keys on KNULLI's virtual pad,
/// KEY_F1 and KEY_F2 by default) and the slider on the side (a switch on the same pad,
/// SW_TABLET_MODE by default; KNULLI's own toggle-switch service reacts to it too). Read from
/// evdev (/dev/input/event*, shared, never grabbed: SDL keeps getting everything), each device on
/// a thread of its own that blocks in `read`. Every key or switch event the port has no use for
/// is written to the log ("unknown input code N"), so that a button can be identified by pressing
/// it. `fm1/input.conf` overrides the codes (and the LEDs, `leds`):
///
/// ```text
/// f1 = 59            ; evdev key code of F1
/// f2 = 60
/// slider = 1         ; evdev switch code of the slider
/// slider_play = 0    ; the slider's value that means PLAY (the other one: NAVIGATE). On the
///                    ; Brick the slider up gives 0, down 1 (confirmed on the device, u3)
/// sdl_f1 = 0         ; F1/F2 as SDL raw joystick buttons, where evdev cannot be read
/// sdl_f2 = 1
/// leds = on          ; off | auto | on (see `leds`; on is the default)
/// led_f1 = 9         ; the LED (sunxi_led<n>) under F1 (left), and under F2 (right); both
/// led_f2 = 8         ; checked on the device (u3: led9r lit the left button, led8g the right)
/// ```
mod evin {
    use super::Pad;
    use std::{
        path::Path,
        sync::{
            atomic::{AtomicBool, AtomicI32, Ordering},
            Mutex, OnceLock,
        },
    };

    pub enum Ext {
        Key(Pad, bool),
        Slider(i32),
    }

    #[derive(Clone, Debug)]
    pub struct Conf {
        pub f1: u16,
        pub f2: u16,
        pub slider: u16,
        pub slider_play: i32,
        pub sdl_f1: u8,
        pub sdl_f2: u8,
        pub leds: String,
        pub led_f1: u32,
        pub led_f2: u32,
    }

    impl Default for Conf {
        fn default() -> Conf {
            Conf { f1: 59, f2: 60, slider: 1, slider_play: 0, sdl_f1: 0, sdl_f2: 1, leds: "on".into(), led_f1: 9, led_f2: 8 }
        }
    }

    static CONF: OnceLock<Conf> = OnceLock::new();
    static QUEUE: Mutex<Vec<Ext>> = Mutex::new(Vec::new());
    /// the slider's position (-1: no slider found)
    pub static SLIDER: AtomicI32 = AtomicI32::new(-1);
    /// F1 and F2 come from evdev (else from SDL's raw joystick buttons)
    pub static KEYS: AtomicBool = AtomicBool::new(false);

    pub fn conf() -> &'static Conf {
        CONF.get_or_init(Conf::default)
    }

    pub fn push(e: Ext) {
        if let Ok(mut q) = QUEUE.lock() {
            q.push(e);
        }
    }

    pub fn drain() -> Vec<Ext> {
        QUEUE.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default()
    }

    /// The slider's position as a mode: Some(true) NAVIGATE, Some(false) PLAY, None: no slider.
    pub fn slider_navigate() -> Option<bool> {
        let v = SLIDER.load(Ordering::Relaxed);
        (v >= 0).then(|| v != conf().slider_play)
    }

    fn read_conf(path: &Path) -> Conf {
        let mut c = Conf::default();
        let Ok(text) = std::fs::read_to_string(path) else { return c };
        for (n, raw) in text.lines().enumerate() {
            let line = raw.split([';', '#']).next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let bad = || eprintln!("Input: {}, line {}: not understood: {raw}", path.display(), n + 1);
            let Some((k, v)) = line.split_once('=') else {
                bad();
                continue;
            };
            let (k, v) = (k.trim().to_lowercase(), v.trim());
            let num = v.parse::<u32>().ok();
            match (k.as_str(), num) {
                ("f1", Some(x)) => c.f1 = x as u16,
                ("f2", Some(x)) => c.f2 = x as u16,
                ("slider", Some(x)) => c.slider = x as u16,
                ("slider_play", Some(x)) => c.slider_play = x as i32,
                ("sdl_f1", Some(x)) => c.sdl_f1 = x as u8,
                ("sdl_f2", Some(x)) => c.sdl_f2 = x as u8,
                ("led_f1", Some(x)) => c.led_f1 = x,
                ("led_f2", Some(x)) => c.led_f2 = x,
                ("leds", _) if ["off", "auto", "on"].contains(&v) => c.leds = v.into(),
                _ => bad(),
            }
        }
        eprintln!("Input: {} read", path.display());
        c
    }

    /// Read `<dir>/input.conf` and start reading the devices.
    pub fn start(dir: &Path) {
        let c = read_conf(&dir.join("input.conf"));
        eprintln!(
            "Input: F1 = key {} (left), F2 = key {} (right), slider = switch {} ({} = PLAY, {} = NAVIGATE); SDL raw buttons b{}/b{} where evdev gives no F1/F2",
            c.f1, c.f2, c.slider, c.slider_play, 1 - c.slider_play.clamp(0, 1), c.sdl_f1, c.sdl_f2
        );
        let _ = CONF.set(c);
        scan();
        // (testing on a machine without them: FM1_TEST_PRO=1 shows the sticks' and F1/F2's rows)
        if std::env::var_os("FM1_TEST_PRO").is_some() {
            super::PRO.store(true, Ordering::Relaxed);
            KEYS.store(true, Ordering::Relaxed);
        }
    }

    #[cfg(target_os = "linux")]
    fn scan() {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        extern "C" {
            fn open(path: *const std::ffi::c_char, flags: i32, ...) -> i32;
            fn ioctl(fd: i32, request: u64, ...) -> i32;
            fn close(fd: i32) -> i32;
        }
        // _IOC(_IOC_READ, 'E', nr, len)
        let ior = |nr: u64, len: u64| (2u64 << 30) | (len << 16) | ((b'E' as u64) << 8) | nr;
        let has = |bits: &[u8], code: u16| bits.get(code as usize / 8).is_some_and(|b| b >> (code % 8) & 1 != 0);
        let conf = conf();
        let mut paths: Vec<_> = std::fs::read_dir("/dev/input").into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("event"))).collect();
        paths.sort();
        for path in paths {
            let Ok(c) = CString::new(path.as_os_str().as_bytes()) else { continue };
            // SAFETY: a plain open, read only (O_CLOEXEC)
            let fd = unsafe { open(c.as_ptr(), 0x80000) };
            if fd < 0 {
                eprintln!("Input: {} cannot be read", path.display());
                continue;
            }
            let (mut name, mut types, mut keys, mut sws, mut sw_now) = ([0u8; 128], [0u8; 8], [0u8; 96], [0u8; 8], [0u8; 8]);
            // SAFETY: EVIOCGNAME and EVIOCGBIT into buffers of the lengths given
            unsafe {
                ioctl(fd, ior(0x06, 128), name.as_mut_ptr());
                ioctl(fd, ior(0x20, 8), types.as_mut_ptr());
                ioctl(fd, ior(0x21, 96), keys.as_mut_ptr());
                ioctl(fd, ior(0x25, 8), sws.as_mut_ptr());
                ioctl(fd, ior(0x1b, 8), sw_now.as_mut_ptr());
            }
            let name = String::from_utf8_lossy(&name[..name.iter().position(|&b| b == 0).unwrap_or(0)]).into_owned();
            if !has(&types, 1) && !has(&types, 5) {
                // SAFETY: the fd opened above
                unsafe { close(fd) };
                continue;
            }
            let mut found = Vec::new();
            if has(&keys, conf.f1) || has(&keys, conf.f2) {
                KEYS.store(true, Ordering::Relaxed);
                found.push(format!("F1 {} F2 {}", has(&keys, conf.f1), has(&keys, conf.f2)));
            }
            if has(&types, 5) && has(&sws, conf.slider) {
                let v = has(&sw_now, conf.slider) as i32;
                SLIDER.store(v, Ordering::Relaxed);
                found.push(format!("slider at {v} ({})", if v == conf.slider_play { "PLAY" } else { "NAVIGATE" }));
            }
            eprintln!("Input: {} \"{name}\"{}", path.display(), if found.is_empty() { String::new() } else { format!(": {}", found.join(", ")) });
            let spawned = std::thread::Builder::new().name("fm1-evin".into()).spawn(move || read_events(fd, name));
            if spawned.is_err() {
                // SAFETY: the fd opened above
                unsafe { close(fd) };
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn scan() {}

    /// A device's events, for ever (struct input_event: a 16-byte time, type, code, value).
    #[cfg(target_os = "linux")]
    fn read_events(fd: i32, name: String) {
        extern "C" {
            fn read(fd: i32, buf: *mut std::ffi::c_void, n: usize) -> isize;
        }
        let mut buf = [0u8; 24 * 32];
        loop {
            // SAFETY: a read into the buffer
            let n = unsafe { read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                eprintln!("Input: reading \"{name}\" ended");
                return;
            }
            for ev in buf[..n as usize].chunks_exact(24) {
                let typ = u16::from_ne_bytes([ev[16], ev[17]]);
                let code = u16::from_ne_bytes([ev[18], ev[19]]);
                let value = i32::from_ne_bytes([ev[20], ev[21], ev[22], ev[23]]);
                event(&name, typ, code, value);
            }
        }
    }

    fn event(name: &str, typ: u16, code: u16, value: i32) {
        let conf = conf();
        match typ {
            // (key autorepeat is left out)
            1 if value != 2 => {
                if code == conf.f1 || code == conf.f2 {
                    push(Ext::Key(if code == conf.f1 { Pad::F1 } else { Pad::F2 }, value == 1));
                } else if !(304..=318).contains(&code) && ![114, 115, 116].contains(&code) {
                    // (the game buttons, volume and power are known; anything else is said)
                    eprintln!("Input: unknown input code {code} (key, value {value}) from \"{name}\"");
                }
            }
            5 => {
                if code == conf.slider {
                    SLIDER.store(value, Ordering::Relaxed);
                    eprintln!("Input: slider {value} ({})", if value == conf.slider_play { "PLAY" } else { "NAVIGATE" });
                    push(Ext::Slider(value));
                } else {
                    eprintln!("Input: unknown input code {code} (switch, value {value}) from \"{name}\"");
                }
            }
            _ => {}
        }
    }

    /// (testing) As if the device had sent it.
    pub fn test_event(typ: u16, code: u16, value: i32) {
        event("test script", typ, code, value);
    }
}

/// (u1, u3) The Brick's LEDs (sunxi_led<n>, each with r, g and b brightness files), as mapped on a
/// Brick Pro with knulli-rgb paused (2026-12-14):
///
/// - 9: under F1 (left), 8: under F2 (right) (`led_f1`/`led_f2` in input.conf);
/// - 10-13: the ring round the left stick, 14-17: round the right stick;
/// - 0-7: the back, along the top (4-7 and 0-3; which is left seen from the front is not certain,
///   so they are used as one group); 18-22: the rear shoulder buttons.
///
/// What they show while a firmware runs: F1 blinks red while REC is on, F2 is amber while a
/// function button is latched (as in u1); the back and shoulder LEDs show the layer held, dimmed,
/// in the hub's colours as the LEDs show them (FUNCTION amber, KNOBS cyan, KEYS pink; PLAY and NAVIGATE: nothing), and
/// blink red with REC; a stick's ring lights when one of its knobs turns (left KNOB1/2, right
/// KNOB3/4) and fades over a second, and in KNOBS the ring of the chosen knob stays faintly lit.
///
/// KNULLI's RGB daemon (knulli-rgb) draws every LED about 30 times a second, so with it running
/// nothing would stay lit: `leds = on` (the default) pauses it (SIGSTOP) while the port shows
/// anything and lets it go on (SIGCONT) as soon as all are dark again, when the firmware is left
/// and when the port ends (also on SIGTERM, SIGINT, SIGHUP, SIGSEGV, SIGABRT; FM-1.sh continues
/// it again after the port in any case); `leds = auto` uses the LEDs only when the daemon does
/// not run; `leds = off` never touches them. What each LED showed before is written back when they
/// go dark. The writes are made by a thread of their own, at most 30 times a second, and only
/// for the values that changed.
mod leds {
    use std::{
        ffi::CString,
        sync::{
            atomic::{AtomicI32, Ordering},
            Condvar, Mutex,
        },
        time::{Duration, Instant},
    };

    extern "C" {
        fn open(path: *const std::ffi::c_char, flags: i32, ...) -> i32;
        fn write(fd: i32, buf: *const std::ffi::c_void, n: usize) -> isize;
        fn close(fd: i32) -> i32;
        fn kill(pid: i32, sig: i32) -> i32;
        fn signal(sig: i32, handler: usize) -> usize;
        fn raise(sig: i32) -> i32;
    }
    #[cfg(target_os = "linux")]
    const SIG: (i32, i32) = (19, 18);
    #[cfg(not(target_os = "linux"))]
    const SIG: (i32, i32) = (17, 19);

    pub type Rgb = [u8; 3];

    /// (u4) The hub's colours as the Brick's LEDs show them. The screen's #f2c46d, #42f5f5 and
    /// #f4c0cb come out green on the LEDs, whose green is far brighter than their red and blue,
    /// so each keeps one channel strong and the others low (by eye on a Brick Pro, 2026-12-16:
    /// amber 255/60-170/0 all read as amber, cyan 0/90-220/255 as cyan, pink 255/15/50 as pink).
    pub const AMBER: Rgb = [255, 110, 0];
    pub const CYAN: Rgb = [0, 150, 255];
    pub const PINK: Rgb = [255, 15, 50];

    /// What the port wants shown; black: nothing (the daemon's or what was there before).
    #[derive(Clone, Copy, PartialEq, Default, Debug)]
    pub struct Frame {
        pub f1: Rgb,
        pub f2: Rgb,
        /// the back and the shoulder buttons
        pub layer: Rgb,
        /// the left and the right stick's ring
        pub rings: [Rgb; 2],
    }

    /// The groups, in Frame's order, and the LEDs (sunxi_led<n>) in each.
    fn groups(f1: u32, f2: u32) -> [Vec<u32>; 5] {
        [vec![f1], vec![f2], (0..8).chain(18..23).collect(), (10..14).collect(), (14..18).collect()]
    }

    struct Led {
        group: usize,
        /// r, g, b: the brightness file, and what it held
        chans: [(CString, u8); 3],
        now: Rgb,
    }

    struct State {
        leds: Vec<Led>,
        /// the RGB daemon, if it runs and may be paused
        daemon: Option<i32>,
    }

    static STATE: Mutex<Option<State>> = Mutex::new(None);
    /// what the port wants shown, and the writer's wake-up
    static WANT: Mutex<Option<Frame>> = Mutex::new(None);
    static WAKE: Condvar = Condvar::new();
    /// the daemon while it is paused (for the signal handler)
    static PAUSED: AtomicI32 = AtomicI32::new(0);

    /// (no allocation: also called from the signal handler)
    fn put(path: &CString, value: u8) {
        let mut text = [0u8; 4];
        let mut n = 0;
        if value >= 100 {
            text[n] = b'0' + value / 100;
            n += 1;
        }
        if value >= 10 {
            text[n] = b'0' + value / 10 % 10;
            n += 1;
        }
        text[n] = b'0' + value % 10;
        text[n + 1] = b'\n';
        // SAFETY: open, write, close of a sysfs file (async-signal-safe calls)
        unsafe {
            let fd = open(path.as_ptr(), 1);
            if fd >= 0 {
                write(fd, text.as_ptr().cast(), n + 2);
                close(fd);
            }
        }
    }

    fn daemon() -> Option<i32> {
        let pid = std::fs::read_to_string("/var/run/knulli-rgb.pid").ok()?.trim().parse::<i32>().ok()?;
        let cmd = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        String::from_utf8_lossy(&cmd).contains("knulli-rgb").then_some(pid)
    }

    pub fn init() {
        let conf = super::evin::conf();
        if conf.leds == "off" {
            eprintln!("LEDs: off (input.conf)");
            return;
        }
        let chan = |n: u32, c: char| format!("/sys/class/leds/sunxi_led{n}{c}/brightness");
        let read = |n: u32| -> Option<[(CString, u8); 3]> {
            let mut three = Vec::new();
            for c in ['r', 'g', 'b'] {
                let path = chan(n, c);
                let v = std::fs::read_to_string(&path).ok().and_then(|t| t.trim().parse::<u8>().ok())?;
                three.push((CString::new(path).ok()?, v));
            }
            three.try_into().ok()
        };
        let mut leds = Vec::new();
        let mut missing = Vec::new();
        for (group, ns) in groups(conf.led_f1, conf.led_f2).into_iter().enumerate() {
            for n in ns {
                match read(n) {
                    Some(chans) => {
                        let now = [chans[0].1, chans[1].1, chans[2].1];
                        leds.push(Led { group, chans, now });
                    }
                    // (F1's and F2's are needed; the others are there on a Pro)
                    None if group < 2 => {
                        eprintln!("LEDs: {} cannot be read: not used", chan(n, 'r'));
                        return;
                    }
                    None => missing.push(n),
                }
            }
        }
        let daemon = daemon();
        if daemon.is_some() && conf.leds != "on" {
            eprintln!("LEDs: knulli-rgb draws them ~30 times a second: not used (leds = auto in input.conf; leds = on pauses it while the port shows something)");
            return;
        }
        eprintln!(
            "LEDs: F1 sunxi_led{}, F2 sunxi_led{}, {} more (back, shoulders, stick rings){}{}",
            conf.led_f1,
            conf.led_f2,
            leds.len().saturating_sub(2),
            if missing.is_empty() { String::new() } else { format!("; not here: {missing:?}") },
            if let Some(p) = daemon { format!("; knulli-rgb (pid {p}) is paused while the port shows something") } else { String::new() }
        );
        if let Ok(mut s) = STATE.lock() {
            *s = Some(State { leds, daemon });
        }
        // SAFETY: a handler that makes async-signal-safe calls only
        unsafe {
            for sig in [1, 2, 6, 11, 15] {
                signal(sig, on_signal as extern "C" fn(i32) as usize);
            }
        }
        let _ = std::thread::Builder::new().name("fm1-leds".into()).spawn(writer);
    }

    /// What the LEDs are to show (cheap: the writer thread does the rest).
    pub fn show(frame: Frame) {
        if let Ok(mut w) = WANT.lock() {
            if *w != Some(frame) {
                *w = Some(frame);
                WAKE.notify_one();
            }
        }
    }

    /// The writer: waits for a change, writes what differs, at most every 33 ms.
    fn writer() {
        let mut shown: Option<Frame> = None;
        loop {
            let frame = {
                let Ok(mut w) = WANT.lock() else { return };
                while *w == shown || w.is_none() {
                    w = match WAKE.wait(w) {
                        Ok(w) => w,
                        Err(_) => return,
                    };
                }
                w.unwrap_or_default()
            };
            apply(&frame);
            shown = Some(frame);
            std::thread::sleep(Duration::from_millis(33));
        }
    }

    fn apply(frame: &Frame) {
        let Ok(mut guard) = STATE.lock() else { return };
        let Some(s) = guard.as_mut() else { return };
        let by_group = [frame.f1, frame.f2, frame.layer, frame.rings[0], frame.rings[1]];
        let dark = by_group.iter().all(|c| *c == [0; 3]);
        if !dark {
            if let Some(pid) = s.daemon.filter(|_| PAUSED.load(Ordering::SeqCst) == 0) {
                // SAFETY: a signal to the daemon's process
                unsafe { kill(pid, SIG.0) };
                PAUSED.store(pid, Ordering::SeqCst);
                eprintln!("LEDs: knulli-rgb paused");
            }
        }
        for led in &mut s.leds {
            // (all dark: what each showed before; else black where the port shows nothing)
            let want = if dark { [led.chans[0].1, led.chans[1].1, led.chans[2].1] } else { by_group[led.group] };
            for c in 0..3 {
                if want[c] != led.now[c] {
                    put(&led.chans[c].0, want[c]);
                }
            }
            led.now = want;
        }
        if dark {
            let pid = PAUSED.swap(0, Ordering::SeqCst);
            if pid != 0 {
                // SAFETY: a signal to the daemon's process
                unsafe { kill(pid, SIG.1) };
                eprintln!("LEDs: knulli-rgb continued");
            }
        }
    }

    /// All dark again and the daemon going on, at once (a firmware left, the port ending).
    pub fn release() {
        if let Ok(mut w) = WANT.lock() {
            *w = Some(Frame::default());
        }
        apply(&Frame::default());
    }

    /// A colour at `level` (0..1) of its full brightness.
    pub fn dim(c: Rgb, level: f32) -> Rgb {
        let l = level.clamp(0.0, 1.0);
        [(c[0] as f32 * l) as u8, (c[1] as f32 * l) as u8, (c[2] as f32 * l) as u8]
    }

    /// A stick's ring after its knobs' last turns: full at a turn, gone a second later.
    pub fn fade(at: Option<Instant>, now: Instant) -> f32 {
        at.map_or(0.0, |t| 1.0 - now.saturating_duration_since(t).as_secs_f32())
    }

    /// SIGTERM, SIGINT, SIGHUP, SIGSEGV, SIGABRT: the daemon goes on and the LEDs are put back;
    /// then the signal's own action.
    extern "C" fn on_signal(sig: i32) {
        let pid = PAUSED.swap(0, Ordering::SeqCst);
        if pid != 0 {
            // SAFETY: async-signal-safe calls
            unsafe { kill(pid, SIG.1) };
        }
        // (try_lock: the lock may be held by the interrupted thread)
        if let Ok(guard) = STATE.try_lock() {
            if let Some(s) = guard.as_ref() {
                for led in &s.leds {
                    for (path, v) in &led.chans {
                        put(path, *v);
                    }
                }
            }
        }
        // SAFETY: the default action, raised again
        unsafe {
            signal(sig, 0);
            raise(sig);
        }
    }

    /// While a firmware runs: the LEDs are let go when it is left.
    pub struct Session;
    impl Drop for Session {
        fn drop(&mut self) {
            release();
        }
    }
}

/// (u3) The pictures on the picker's cards, made off the picker's thread.
///
/// - A firmware's own screen: `saves/<sha>.screen`, the LCD as it was when the user last left the
///   firmware (written by `Picker::play`), RGB565.
/// - The hub's picture of a firmware: its maker's card picture, the file the maker's
///   `fmhub.json` names (`image`), read from the maker's GitHub repository
///   (raw.githubusercontent.com/<repo>/HEAD/<image>) by `hub::get_picture`, at most once per
///   commit the hub read it at (fmhub `sha`); never the hub's own copies (under /fw/, which its
///   robots.txt keeps clients out of). PNG and JPEG; it is scaled down once to at most 320 x 320
///   and kept as such, as a PNG, in `<dir>/hub/pics/<id>-<sha>.png` (the original is not kept).
///   A picture that cannot be had (not there, another format, over 4 MB) is not tried again the
///   same day, UTC (`<id>-<sha>.fail`); no network: no picture is tried again that day
///   (`pics/offline`), unless the hub's list is read again (START).
///
/// At most two worker threads; the picker asks only for the cards it shows or shows next, and a
/// card that has left the screen for two seconds is not fetched.
mod pics {
    use std::{
        collections::{HashMap, VecDeque},
        fs,
        path::{Path, PathBuf},
        sync::{Arc, Mutex, OnceLock},
        thread,
        time::Instant,
    };

    pub const MOST: usize = 320;
    const WORKERS: usize = 2;
    const BIGGEST: u64 = 4 << 20;

    pub struct Pic {
        pub w: usize,
        pub h: usize,
        /// RGBA
        pub px: Vec<u8>,
    }

    pub enum Src {
        /// a firmware's own screen
        Screen(PathBuf),
        /// the hub's picture: the maker's repository and the path in it; the cache's name
        Hub { repo: String, path: String, dir: PathBuf, name: String, net: bool },
    }

    enum State {
        /// asked for, last when (a card that has left the screen for a while is not made)
        Queued(Instant),
        Ready(Arc<Pic>),
        Failed,
    }

    #[derive(Default, Clone, Debug)]
    pub struct Stats {
        pub asked: u32,
        pub cached: u32,
        pub fetched: u32,
        pub failed: u32,
        pub bytes: u64,
        pub first: Option<Instant>,
        pub last: Option<Instant>,
    }

    #[derive(Default)]
    struct Inner {
        map: HashMap<String, State>,
        queue: VecDeque<(String, Src)>,
        running: usize,
        gen: u64,
        stats: Stats,
    }

    fn inner() -> &'static Mutex<Inner> {
        static I: OnceLock<Mutex<Inner>> = OnceLock::new();
        I.get_or_init(Mutex::default)
    }

    /// The picture `key`, if it is ready.
    pub fn get(key: &str) -> Option<Arc<Pic>> {
        match inner().lock().ok()?.map.get(key) {
            Some(State::Ready(p)) => Some(p.clone()),
            _ => None,
        }
    }

    /// Nothing will come of `key` (failed, or not to be had).
    pub fn failed(key: &str) -> bool {
        matches!(inner().lock().map(|i| matches!(i.map.get(key), Some(State::Failed))), Ok(true))
    }

    pub fn take_stats() -> Stats {
        inner().lock().map(|mut i| std::mem::take(&mut i.stats)).unwrap_or_default()
    }

    /// Forget `key` (its file changed): asked for again, it is read again.
    pub fn forget(key: &str) {
        if let Ok(mut i) = inner().lock() {
            i.map.remove(key);
        }
    }

    /// Every picture that could not be had is asked for again when next shown (the network is
    /// back; a picture that failed by itself still waits for the next day).
    pub fn forget_failed() {
        if let Ok(mut i) = inner().lock() {
            i.map.retain(|_, s| !matches!(s, State::Failed));
        }
    }

    /// Ask for `key` (once; a worker makes it).
    pub fn want(key: &str, src: Src) {
        let Ok(mut i) = inner().lock() else { return };
        match i.map.get_mut(key) {
            Some(State::Queued(when)) => {
                *when = Instant::now();
                return;
            }
            Some(_) => return,
            None => {}
        }
        i.map.insert(key.to_string(), State::Queued(Instant::now()));
        if matches!(src, Src::Hub { .. }) {
            i.stats.asked += 1;
            i.stats.first.get_or_insert_with(Instant::now);
        }
        i.queue.push_back((key.to_string(), src));
        if i.running < WORKERS {
            i.running += 1;
            let _ = thread::Builder::new().name("fm1-pics".into()).spawn(worker);
        }
    }

    fn worker() {
        super::demote(super::os_tid());
        loop {
            let job = {
                let Ok(mut i) = inner().lock() else { return };
                match i.queue.pop_back() {
                    // (not asked for in the last two seconds: off the screen, so not made now;
                    // asked for again, it is queued again)
                    Some(job) if matches!(i.map.get(&job.0), Some(State::Queued(when)) if when.elapsed().as_secs_f32() > 2.0) => {
                        i.map.remove(&job.0);
                        if matches!(job.1, Src::Hub { .. }) {
                            i.stats.asked -= 1;
                        }
                        continue;
                    }
                    Some(job) => job,
                    None => {
                        i.running -= 1;
                        return;
                    }
                }
            };
            let (key, src) = job;
            let hub = matches!(src, Src::Hub { .. });
            let result = make(&src);
            let Ok(mut i) = inner().lock() else { return };
            match result {
                Ok((pic, how, bytes)) => {
                    if hub {
                        match how {
                            How::Cached => i.stats.cached += 1,
                            How::Fetched => i.stats.fetched += 1,
                        }
                        i.stats.bytes += bytes;
                        i.stats.last = Some(Instant::now());
                    }
                    i.map.insert(key, State::Ready(Arc::new(pic)));
                }
                Err(why) => {
                    if hub {
                        i.stats.failed += 1;
                        if !why.is_empty() {
                            eprintln!("Pics: {key}: {why}");
                        }
                    }
                    i.map.insert(key, State::Failed);
                }
            }
            i.gen += 1;
        }
    }

    enum How {
        Cached,
        Fetched,
    }

    fn make(src: &Src) -> Result<(Pic, How, u64), String> {
        match src {
            Src::Screen(path) => {
                let b = fs::read(path).map_err(|e| e.to_string())?;
                screen(&b).map(|p| (p, How::Cached, 0)).ok_or_else(|| "not a screen".into())
            }
            Src::Hub { repo, path, dir, name, net } => {
                let kept = dir.join(format!("{name}.png"));
                if let Some(p) = fs::read(&kept).ok().and_then(|b| unpack(&b)) {
                    return Ok((p, How::Cached, 0));
                }
                // (a picture that failed, or the network that was not there, is not tried again the
                // same day, UTC)
                let fail = dir.join(format!("{name}.fail"));
                let offline = dir.join("offline");
                if today(&fail) || today(&offline) || !net || repo.is_empty() {
                    return Err(String::new());
                }
                let _ = fs::create_dir_all(dir);
                let tmp = dir.join(format!(".{name}.part"));
                let t0 = Instant::now();
                let got = super::hub::get_picture(repo, path, &tmp, BIGGEST).and_then(|()| fs::read(&tmp).map_err(|e| e.to_string()));
                let _ = fs::remove_file(&tmp);
                let result = got.and_then(|bytes| {
                    let pic = decode(&bytes)?;
                    Ok((pic, bytes.len() as u64))
                });
                match result {
                    Ok((pic, n)) => {
                        // (an older picture of the same firmware goes)
                        let id = name.rsplit_once('-').map_or(name.as_str(), |p| p.0);
                        for e in fs::read_dir(dir).into_iter().flatten().flatten() {
                            let f = e.file_name().to_string_lossy().into_owned();
                            if f.rsplit_once('-').is_some_and(|p| p.0 == id) && f != format!("{name}.png") {
                                let _ = fs::remove_file(e.path());
                            }
                        }
                        if let Some(b) = pack(&pic) {
                            let part = dir.join(format!(".{name}.png"));
                            if fs::write(&part, b).is_ok() {
                                let _ = fs::rename(&part, &kept);
                            }
                        }
                        eprintln!("Pics: {name}: {} bytes from {repo} in {} ms, {}x{}", n, t0.elapsed().as_millis(), pic.w, pic.h);
                        Ok((pic, How::Fetched, n))
                    }
                    Err(why) => {
                        let _ = fs::write(if why.starts_with("offline") { &offline } else { &fail }, format!("{why}\n"));
                        Err(why)
                    }
                }
            }
        }
    }

    /// A screen file: "FMS1", width and height (u16 LE), RGB565 pixels (u16 LE).
    pub fn screen_file(w: usize, h: usize, px: &[u16]) -> Vec<u8> {
        let mut out = b"FMS1".to_vec();
        out.extend((w as u16).to_le_bytes());
        out.extend((h as u16).to_le_bytes());
        for p in px {
            out.extend(p.to_le_bytes());
        }
        out
    }

    fn screen(b: &[u8]) -> Option<Pic> {
        let (w, h) = (u16::from_le_bytes([*b.get(4)?, *b.get(5)?]) as usize, u16::from_le_bytes([*b.get(6)?, *b.get(7)?]) as usize);
        if &b[..4] != b"FMS1" || b.len() != 8 + w * h * 2 || w == 0 || h == 0 {
            return None;
        }
        let mut px = Vec::with_capacity(w * h * 4);
        for c in b[8..].chunks_exact(2) {
            let v = u16::from_le_bytes([c[0], c[1]]);
            let (r, g, bl) = ((v >> 11) & 31, (v >> 5) & 63, v & 31);
            px.extend([(r << 3 | r >> 2) as u8, (g << 2 | g >> 4) as u8, (bl << 3 | bl >> 2) as u8, 255]);
        }
        Some(Pic { w, h, px })
    }

    /// The picture as kept here: already scaled, as an RGBA PNG (a tenth or less of the raw
    /// pixels' size on the SD card; read back in a few ms, on a worker).
    fn pack(p: &Pic) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        let mut e = png::Encoder::new(&mut out, p.w as u32, p.h as u32);
        e.set_color(png::ColorType::Rgba);
        e.set_depth(png::BitDepth::Eight);
        e.set_compression(png::Compression::Fast);
        e.write_header().ok()?.write_image_data(&p.px).ok()?;
        Some(out)
    }

    fn unpack(b: &[u8]) -> Option<Pic> {
        let p = decode(b).ok()?;
        (p.w <= MOST && p.h <= MOST).then_some(p)
    }

    /// PNG or JPEG to RGBA, scaled down to at most MOST x MOST.
    fn decode(b: &[u8]) -> Result<Pic, String> {
        let (w, h, px) = if b.starts_with(b"\x89PNG") {
            let mut d = png::Decoder::new(std::io::Cursor::new(b));
            d.set_transformations(png::Transformations::normalize_to_color8());
            let mut r = d.read_info().map_err(|e| format!("PNG: {e}"))?;
            let info = r.info();
            let (w, h) = (info.width as usize, info.height as usize);
            if w * h > 4096 * 4096 {
                return Err("too big".into());
            }
            let mut buf = vec![0; r.output_buffer_size().ok_or("PNG: size")?];
            let frame = r.next_frame(&mut buf).map_err(|e| format!("PNG: {e}"))?;
            let n = match frame.color_type {
                png::ColorType::Grayscale => 1,
                png::ColorType::GrayscaleAlpha => 2,
                png::ColorType::Rgb => 3,
                png::ColorType::Rgba => 4,
                png::ColorType::Indexed => return Err("PNG: palette left".into()),
            };
            (w, h, rgba(&buf[..frame.buffer_size()], n, frame.line_size, w, h))
        } else if b.starts_with(&[0xff, 0xd8]) {
            let mut d = zune_jpeg::JpegDecoder::new(std::io::Cursor::new(b));
            d.decode_headers().map_err(|e| format!("JPEG: {e:?}"))?;
            let (w, h) = d.dimensions().ok_or("JPEG: size")?;
            if w * h > 4096 * 4096 {
                return Err("too big".into());
            }
            let px = d.decode().map_err(|e| format!("JPEG: {e:?}"))?;
            let n = px.len() / (w * h).max(1);
            if !(1..=4).contains(&n) {
                return Err("JPEG: channels".into());
            }
            (w, h, rgba(&px, n, w * n, w, h))
        } else {
            return Err("neither PNG nor JPEG".into());
        };
        Ok(shrink(Pic { w, h, px }))
    }

    fn rgba(src: &[u8], n: usize, line: usize, w: usize, h: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let p = &src[y * line + x * n..][..n];
                out.extend(match n {
                    1 => [p[0], p[0], p[0], 255],
                    2 => [p[0], p[0], p[0], p[1]],
                    3 => [p[0], p[1], p[2], 255],
                    _ => [p[0], p[1], p[2], p[3]],
                });
            }
        }
        out
    }

    /// Down to at most MOST x MOST, each pixel the mean of the box it stands for.
    fn shrink(p: Pic) -> Pic {
        let f = (p.w.max(p.h) as f32 / MOST as f32).max(1.0);
        if f <= 1.0 {
            return p;
        }
        let (w, h) = (((p.w as f32 / f) as usize).max(1), ((p.h as f32 / f) as usize).max(1));
        let mut px = vec![0u8; w * h * 4];
        for y in 0..h {
            let (y0, y1) = (y * p.h / h, ((y + 1) * p.h / h).max(y * p.h / h + 1));
            for x in 0..w {
                let (x0, x1) = (x * p.w / w, ((x + 1) * p.w / w).max(x * p.w / w + 1));
                let mut sum = [0u32; 4];
                for sy in y0..y1 {
                    for sx in x0..x1 {
                        let s = &p.px[(sy * p.w + sx) * 4..][..4];
                        // (colour weighted by its alpha, so transparent edges do not darken)
                        let a = s[3] as u32;
                        for c in 0..3 {
                            sum[c] += s[c] as u32 * a;
                        }
                        sum[3] += a;
                    }
                }
                let n = ((y1 - y0) * (x1 - x0)) as u32;
                let d = &mut px[(y * w + x) * 4..][..4];
                for c in 0..3 {
                    d[c] = (sum[c] / sum[3].max(1)) as u8;
                }
                d[3] = (sum[3] / n) as u8;
            }
        }
        Pic { w, h, px }
    }

    /// The file was written today (UTC).
    fn today(path: &Path) -> bool {
        let day = |t: std::time::SystemTime| t.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() / 86_400);
        fs::metadata(path).ok().and_then(|m| m.modified().ok()).is_some_and(|t| day(t) == day(std::time::SystemTime::now()))
    }
}
