//! Stress runs of the engine with its real windows, config and dictionaries:
//! docs/perf.md has how to run them. Ignored: they need a Windows desktop.

use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::thread::sleep;

use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    GR_GDIOBJECTS, GR_USEROBJECTS, GetCurrentProcess, GetGuiResources,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    VK_DOWN, VK_ESCAPE, VK_OEM_3, VK_RETURN, VK_RIGHT, VK_SPACE,
};
use windows::Win32::UI::TextServices::CLSID_TF_ThreadMgr;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
};
use windows_registry::Key;

use super::*;

// 今天天氣很好我們一起去公園散步然後回家吃晚飯
const KEYS: &str =
    "rup wu0 wu0 fu4 cp3 cl3 ji3 ap7 u4 fu3 fm4 ej/ m06 n04 1j4 b06 c.4 cjo6 ru8 t j03 z04";

/// A document that takes everything and shows nothing.
struct Document {
    thread_mgr: ITfThreadMgr,
    composing: bool,
    preedit: String,
}

impl Frontend for Document {
    fn has_composition(&self) -> bool {
        self.composing
    }
    fn is_context_mutable(&self) -> Result<bool> {
        Ok(true)
    }
    fn caret_rect(&self) -> Result<RECT> {
        Ok(RECT {
            left: 400,
            top: 380,
            right: 402,
            bottom: 400,
        })
    }
    fn popup_parent(&self) -> Result<HWND> {
        Ok(HWND::default())
    }
    fn thread_mgr(&self) -> ITfThreadMgr {
        self.thread_mgr.clone()
    }
    fn insert_text(&mut self, _text: &str) -> Result<()> {
        Ok(())
    }
    fn set_composition_string(
        &mut self,
        _commit: String,
        preedit: String,
        _segments: Vec<(usize, usize)>,
        _cursor: usize,
    ) -> Result<()> {
        self.composing = !preedit.is_empty();
        self.preedit = preedit;
        Ok(())
    }
    fn end_composition(&mut self) -> Result<()> {
        self.composing = false;
        Ok(())
    }
    fn update_lang_buttons(&self, _engine: &Engine) -> Result<()> {
        Ok(())
    }
    fn lang_mode_changed(&self) {}
}

fn ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1e3
}

fn pump() {
    let mut msg = MSG::default();
    while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Between keys: held down, one repeats every 33 ms. Without it the time is
/// mostly waiting for the screen to take the last frame.
static KEY_GAP_MS: AtomicU64 = AtomicU64::new(25);

/// A key down and up, with what it makes the windows draw.
fn press(engine: &mut Engine, ui: &mut Document, vk: u16) -> f64 {
    sleep(Duration::from_millis(KEY_GAP_MS.load(Ordering::Relaxed)));
    let ev = SystemKeyboardEvent::new(vk, 0);
    let start = Instant::now();
    if engine.on_test_keydown(ui, ev).unwrap() {
        engine.on_keydown(ui, ev).unwrap();
    }
    if engine.on_test_keyup(ui, ev).unwrap() {
        engine.on_keyup(ui, ev).unwrap();
    }
    pump();
    ms(start)
}

fn vk(key: char) -> u16 {
    match key {
        ';' => 0xBA,
        ',' => 0xBC,
        '-' => 0xBD,
        '.' => 0xBE,
        '/' => 0xBF,
        key => key.to_ascii_uppercase() as u16,
    }
}

fn type_all(engine: &mut Engine, ui: &mut Document, syllables: usize) -> Vec<f64> {
    let mut times = vec![];
    for syllable in KEYS.split(' ').cycle().take(syllables) {
        for key in syllable.chars() {
            times.push(press(engine, ui, vk(key)));
        }
        if !syllable.ends_with(['3', '4', '6', '7']) {
            times.push(press(engine, ui, VK_SPACE.0));
        }
    }
    times
}

fn report(case: &str, mut times: Vec<f64>) {
    times.sort_by(f64::total_cmp);
    let at = |q: f64| times[((times.len() - 1) as f64 * q) as usize];
    println!(
        "PERF {{\"case\":\"{case}\",\"n\":{},\"p50_ms\":{:.2},\"p95_ms\":{:.2},\"max_ms\":{:.2}}}",
        times.len(),
        at(0.5),
        at(0.95),
        at(1.0)
    );
}

fn resources(case: &str) {
    #[repr(C)]
    #[derive(Default)]
    struct Counters {
        cb: u32,
        page_faults: u32,
        peak_working_set: usize,
        working_set: usize,
        quota: [usize; 4],
        pagefile: usize,
        peak_pagefile: usize,
        private: usize,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn K32GetProcessMemoryInfo(process: *mut c_void, counters: *mut Counters, cb: u32) -> i32;
    }
    let mut c = Counters::default();
    let gdi = unsafe {
        let process = GetCurrentProcess();
        K32GetProcessMemoryInfo(process.0, &mut c, size_of::<Counters>() as u32);
        GetGuiResources(process, GR_GDIOBJECTS)
    };
    let user = user_objects();
    println!(
        "PERF {{\"case\":\"{case}\",\"private_mb\":{:.1},\"working_set_mb\":{:.1},\"gdi\":{gdi},\"user\":{user}}}",
        c.private as f64 / 1e6,
        c.working_set as f64 / 1e6
    );
}

/// The user's settings and dictionaries stay out of it: HKCU and %AppData%
/// are the run's own, under `root`.
fn isolate(root: &Path) {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOverridePredefKey(key: isize, new_key: *mut c_void) -> u32;
    }
    let key: Key = CURRENT_USER.create(r"Software\ime-stress").unwrap();
    assert_eq!(
        unsafe { RegOverridePredefKey(0x8000_0001_u32 as i32 as isize, key.as_raw()) },
        0
    );
    unsafe { env::set_var("AppData", root.join("appdata")) };
    let _ = fs::remove_dir_all(root.join("appdata"));
}

fn start_document() -> Document {
    let root = PathBuf::from(env::var("IME_STRESS").expect("IME_STRESS: the run's folder"));
    isolate(&root);
    let user = env::var("IME_STRESS_USER").unwrap_or_default();
    if !user.is_empty() {
        let to = root.join("appdata").join(PRODUCT_NAME).join("v4");
        fs::create_dir_all(&to).unwrap();
        for file in fs::read_dir(user).unwrap().flatten() {
            fs::copy(file.path(), to.join(file.file_name())).unwrap();
        }
    }
    Config::default().save_reg();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let module = GetModuleHandleW(None).unwrap();
        G_HINSTANCE.store(module.0 as usize, Ordering::Relaxed);
        CandidateList::window_register_class(module.into());
        Notification::window_register_class(module.into());
        Document {
            thread_mgr: CoCreateInstance(&CLSID_TF_ThreadMgr, None, CLSCTX_INPROC_SERVER).unwrap(),
            composing: false,
            preedit: String::new(),
        }
    }
}

fn user_objects() -> u32 {
    unsafe { GetGuiResources(GetCurrentProcess(), GR_USEROBJECTS) }
}

/// Found by the stress run: each message left its window open, hidden, with
/// 4 MB of the program typed into. A day of typing adds up.
#[test]
#[ignore = "needs a Windows desktop and IME_STRESS"]
fn regression_fb20261224a_a_message_closes_the_one_before() {
    let mut ui = start_document();
    let mut engine = Engine::new(&mut ui).unwrap();
    let mut show = |count: usize| {
        for _ in 0..count {
            engine
                .show_message(&ui, "加入：今天", Duration::from_millis(1))
                .unwrap();
            pump();
        }
        user_objects()
    };
    let one = show(1);
    assert_eq!(show(10), one, "windows still open");
}

/// With the candidate list open, a setting another program saved made Enter
/// fail rather than pick, and what was being typed was lost.
#[test]
#[ignore = "needs a Windows desktop and IME_STRESS"]
fn regression_fb20261224b_enter_picks_after_a_setting_changed() {
    let mut ui = start_document();
    let mut engine = Engine::new(&mut ui).unwrap();
    for key in [vk('s'), vk('u'), vk('3'), VK_DOWN.0, VK_RIGHT.0] {
        press(&mut engine, &mut ui, key);
    }
    let picked = engine.candidate_list.as_ref().unwrap().current_sel();
    assert_eq!(picked, 1);
    let candidates = engine.chewing_editor.paginated_candidates().unwrap();
    let candidate = candidates[engine.candidate_indices[picked]].clone();
    assert_ne!(ui.preedit, candidate);

    let mut cfg = Config::default();
    cfg.chewing_tsf.cand_per_page = 5;
    cfg.save_reg();
    press(&mut engine, &mut ui, VK_RETURN.0);
    assert_eq!(ui.preedit, candidate);
    assert!(engine.candidate_list.is_none());

    press(&mut engine, &mut ui, VK_RETURN.0);
    press(&mut engine, &mut ui, vk('s'));
    let options = engine.chewing_editor.editor_options();
    assert_eq!(options.candidates_per_page, 5, "the setting never came in");
}

/// A program getting the focus back gets a new editor. The symbol table left
/// open belonged to the old one: it stayed up, and Enter in it failed.
#[test]
#[ignore = "needs a Windows desktop and IME_STRESS"]
fn regression_fb20261224c_the_list_closes_with_its_editor() {
    let mut ui = start_document();
    let mut engine = Engine::new(&mut ui).unwrap();
    press(&mut engine, &mut ui, VK_OEM_3.0);
    assert!(engine.candidate_list.is_some());

    engine.apply_runtime_config(&ui).unwrap();
    press(&mut engine, &mut ui, VK_RETURN.0);
    assert!(engine.candidate_list.is_none());
}

#[test]
#[ignore = "stress run, needs a Windows desktop"]
fn stress_typing_with_windows() {
    let mut ui = start_document();
    logforth::starter_log::builder()
        .dispatch(|d| d.append(crate::logging::FileLog))
        .apply();
    resources("process");
    let start = Instant::now();
    let mut engine = Engine::new(&mut ui).unwrap();
    report("activate", vec![ms(start)]);
    resources("activated");

    report(
        "read config",
        (0..200)
            .map(|_| {
                let start = Instant::now();
                engine.reload_config().unwrap();
                ms(start)
            })
            .collect(),
    );
    report(
        "focus",
        (0..20)
            .map(|_| {
                let start = Instant::now();
                engine.reload_config().unwrap();
                engine.apply_runtime_config(&ui).unwrap();
                ms(start)
            })
            .collect(),
    );

    type Setting = fn(&mut ChewingTsfConfig);
    let settings: [(&str, Setting); 8] = [
        ("inline", |_| ()),
        ("bar", |c| c.composition_bar = true),
        ("bar wood", |c| {
            c.composition_bar = true;
            c.skin = "wood".to_owned()
        }),
        ("simplified", |c| c.output_simp_chinese = true),
        ("simplified words", |c| {
            c.output_simp_chinese = true;
            c.output_simp_vocabulary = true
        }),
        ("toneless", |c| c.conv_engine = 2),
        ("log debug", |c| c.log_level = "debug".to_owned()),
        ("log trace", |c| c.log_level = "trace".to_owned()),
    ];
    for (name, set) in settings {
        let mut cfg = Config::default();
        set(&mut cfg.chewing_tsf);
        cfg.save_reg();
        let mut times = type_all(&mut engine, &mut ui, 50);
        // The first key takes the setting in.
        report(&format!("{name}/first key"), vec![times.remove(0)]);
        report(&format!("{name}/type 50"), times);
        report(
            &format!("{name}/commit"),
            vec![press(&mut engine, &mut ui, VK_RETURN.0)],
        );

        let (mut open, mut page) = (vec![], vec![]);
        for _ in 0..10 {
            press(&mut engine, &mut ui, vk('u'));
            press(&mut engine, &mut ui, vk('4'));
            open.push(press(&mut engine, &mut ui, VK_DOWN.0));
            for _ in 0..5 {
                page.push(press(&mut engine, &mut ui, VK_SPACE.0));
            }
            press(&mut engine, &mut ui, VK_ESCAPE.0);
            press(&mut engine, &mut ui, VK_RETURN.0);
        }
        report(&format!("{name}/open list"), open);
        report(&format!("{name}/next page"), page);
    }
    resources("every setting");

    KEY_GAP_MS.store(0, Ordering::Relaxed);
    let mut cfg = Config::default();
    cfg.chewing_tsf.composition_bar = true;
    cfg.save_reg();
    for round in 0..=4 {
        for _ in 0..50 {
            type_all(&mut engine, &mut ui, 3);
            press(&mut engine, &mut ui, VK_DOWN.0);
            press(&mut engine, &mut ui, VK_ESCAPE.0);
            engine
                .show_message(&ui, "加入：今天", Duration::from_millis(1))
                .unwrap();
            pump();
            press(&mut engine, &mut ui, VK_RETURN.0);
        }
        resources(&format!("long/{}", (round + 1) * 50));
    }
}
