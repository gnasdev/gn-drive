//! Window-only preferences: language, light/dark, sidebar and inspector
//! widths, and whether the empty-canvas hint has been dismissed.
//!
//! These are not engine settings. They live in a small file under Application
//! Support so a restart keeps the choice, and they never touch rclone.

use std::path::PathBuf;
#[cfg(not(test))]
use std::sync::atomic::AtomicU8;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::inspector;

#[cfg(not(test))]
static LANGUAGE: AtomicU8 = AtomicU8::new(Language::System as u8);
/// Tests run side by side: one that switches the language must not change the
/// words another one reads.
#[cfg(test)]
static LANGUAGE: PerThread = PerThread;
#[cfg(test)]
struct PerThread;
#[cfg(test)]
thread_local!(static THREAD_LANGUAGE: std::cell::Cell<u8> = const { std::cell::Cell::new(Language::System as u8) });
#[cfg(test)]
impl PerThread {
    fn load(&self, _: Ordering) -> u8 {
        THREAD_LANGUAGE.get()
    }
    fn store(&self, value: u8, _: Ordering) {
        THREAD_LANGUAGE.set(value);
    }
}
/// Whether macOS prefers Vietnamese. Read once at start-up.
static SYSTEM_VI: AtomicBool = AtomicBool::new(false);
static LIGHT: AtomicBool = AtomicBool::new(false);
/// Bit pattern of the inspector width. `320.0f32` is `0x43a0_0000`.
static INSPECTOR_WIDTH_BITS: AtomicU32 = AtomicU32::new(0x43a0_0000);
/// Bit pattern of the sidebar width. `260.0f32` is `0x4382_0000`.
static SIDEBAR_WIDTH_BITS: AtomicU32 = AtomicU32::new(0x4382_0000);
static HINT_DISMISSED: AtomicBool = AtomicBool::new(false);

/// The language picker. `System` follows macOS.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum Language {
    #[default]
    System,
    English,
    Vietnamese,
}

impl Language {
    pub(crate) fn key(self) -> &'static str {
        match self {
            Language::System => "system",
            Language::English => "en",
            Language::Vietnamese => "vi",
        }
    }

    pub(crate) fn from_key(key: &str) -> Self {
        match key {
            "en" => Language::English,
            "vi" => Language::Vietnamese,
            _ => Language::System,
        }
    }

    fn vi(self, system_vi: bool) -> bool {
        match self {
            Language::System => system_vi,
            Language::English => false,
            Language::Vietnamese => true,
        }
    }
}

/// What `window.json` remembers. Parsing is separate from the file so tests
/// never write the real preference file.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WindowPrefs {
    pub language: Language,
    pub light: bool,
    pub inspector_width: f32,
    pub sidebar_width: f32,
    pub canvas_hint_dismissed: bool,
}

impl Default for WindowPrefs {
    fn default() -> Self {
        Self {
            language: Language::System,
            light: false,
            inspector_width: inspector::WIDTH,
            sidebar_width: DEFAULT_SIDEBAR_WIDTH,
            canvas_hint_dismissed: false,
        }
    }
}

pub(crate) fn language() -> Language {
    match LANGUAGE.load(Ordering::Relaxed) {
        1 => Language::English,
        2 => Language::Vietnamese,
        _ => Language::System,
    }
}

pub(crate) fn is_vi() -> bool {
    language().vi(SYSTEM_VI.load(Ordering::Relaxed))
}

/// True when the first language macOS prefers is Vietnamese. A per-app choice
/// in System Settings counts, since this reads the app's own list.
#[cfg(target_os = "macos")]
fn system_prefers_vi() -> bool {
    use core_foundation::array::CFArray;
    use core_foundation::base::TCFType;
    use core_foundation::string::CFString;
    // SAFETY: a copy function, so the array is ours to release.
    let languages: CFArray<CFString> = unsafe {
        let raw = core_foundation_sys::locale::CFLocaleCopyPreferredLanguages();
        if raw.is_null() {
            return false;
        }
        CFArray::wrap_under_create_rule(raw)
    };
    languages
        .get(0)
        .is_some_and(|first| is_vietnamese_tag(&first.to_string()))
}

#[cfg(not(target_os = "macos"))]
fn system_prefers_vi() -> bool {
    std::env::var("LANG").is_ok_and(|tag| is_vietnamese_tag(&tag))
}

fn is_vietnamese_tag(tag: &str) -> bool {
    tag.split(['-', '_', '.']).next() == Some("vi")
}

pub(crate) fn is_light() -> bool {
    LIGHT.load(Ordering::Relaxed)
}

/// Historical flow-list width. `workspace::SIDEBAR_WIDTH` is the same number;
/// this copy lives here so preference parsing does not depend on the view.
pub(crate) const DEFAULT_SIDEBAR_WIDTH: f32 = 260.;

pub(crate) fn inspector_width() -> f32 {
    let width = f32::from_bits(INSPECTOR_WIDTH_BITS.load(Ordering::Relaxed));
    if width.is_finite() && width > 0.0 {
        width
    } else {
        inspector::WIDTH
    }
}

pub(crate) fn sidebar_width() -> f32 {
    let width = f32::from_bits(SIDEBAR_WIDTH_BITS.load(Ordering::Relaxed));
    if width.is_finite() && width > 0.0 {
        width
    } else {
        DEFAULT_SIDEBAR_WIDTH
    }
}

pub(crate) fn canvas_hint_dismissed() -> bool {
    HINT_DISMISSED.load(Ordering::Relaxed)
}

/// The empty-canvas hint shows only when the flow has no folders, and it
/// stays hidden after the user dismisses it.
pub(crate) fn show_canvas_hint(node_count: usize, dismissed: bool) -> bool {
    node_count == 0 && !dismissed
}

pub(crate) fn load() {
    SYSTEM_VI.store(system_prefers_vi(), Ordering::Relaxed);
    match std::fs::read_to_string(path()) {
        Ok(text) => apply(&parse_prefs(&text)),
        // First start of this window: take over what the Swift app saved, and
        // write the file so that it is never read again.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            apply(&from_swift(swift_default));
            store();
        }
        Err(_) => {}
    }
}

// i18n:off The SwiftUI app's UserDefaults keys.
/// The theme and language the Swift app saved. A key it never wrote, or a value
/// this window has no setting for, leaves the default.
fn from_swift(saved: impl Fn(&str) -> Option<String>) -> WindowPrefs {
    let mut prefs = WindowPrefs::default();
    match saved("gn-drive:theme").as_deref() {
        Some("light") => prefs.light = true,
        Some("dark") => prefs.light = false,
        _ => {}
    }
    if let Some(locale) = saved("gn-drive:locale") {
        prefs.language = Language::from_key(&locale);
    }
    prefs
}

fn swift_default(key: &str) -> Option<String> {
    let output = std::process::Command::new("/usr/bin/defaults")
        .args(["read", "com.gndrive.app", key])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}
// i18n:on

pub(crate) fn set_language(language: Language) {
    LANGUAGE.store(language as u8, Ordering::Relaxed);
    store();
}

pub(crate) fn set_light(light: bool) {
    LIGHT.store(light, Ordering::Relaxed);
    ns_ui::set_light(light);
    store();
}

pub(crate) fn set_sidebar_width(width: f32) {
    let width = if width.is_finite() && width > 0.0 {
        width
    } else {
        DEFAULT_SIDEBAR_WIDTH
    };
    SIDEBAR_WIDTH_BITS.store(width.to_bits(), Ordering::Relaxed);
    store();
}

pub(crate) fn set_inspector_width(width: f32) {
    let width = if width.is_finite() && width > 0.0 {
        width
    } else {
        inspector::WIDTH
    };
    INSPECTOR_WIDTH_BITS.store(width.to_bits(), Ordering::Relaxed);
    store();
}

pub(crate) fn set_canvas_hint_dismissed(dismissed: bool) {
    HINT_DISMISSED.store(dismissed, Ordering::Relaxed);
    store();
}

// i18n:off The preference file.
pub(crate) fn parse_prefs(text: &str) -> WindowPrefs {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return WindowPrefs {
            language: if text.contains("\"language\": \"vi\"") {
                Language::Vietnamese
            } else {
                Language::System
            },
            light: text.contains("\"light\": true"),
            ..WindowPrefs::default()
        };
    };
    let inspector_width = value
        .get("inspectorWidth")
        .and_then(serde_json::Value::as_f64)
        .filter(|width| width.is_finite() && *width > 0.0)
        .map(|width| width as f32)
        .unwrap_or(inspector::WIDTH);
    WindowPrefs {
        // `locale` is the key older builds wrote. They wrote "en" without
        // being asked, so only "vi" counts as a choice.
        language: match value.get("language").and_then(serde_json::Value::as_str) {
            Some(key) => Language::from_key(key),
            None if value.get("locale").and_then(serde_json::Value::as_str) == Some("vi") => {
                Language::Vietnamese
            }
            None => Language::System,
        },
        light: value
            .get("light")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        inspector_width,
        sidebar_width: value
            .get("sidebarWidth")
            .and_then(serde_json::Value::as_f64)
            .filter(|width| width.is_finite() && *width > 0.0)
            .map(|width| width as f32)
            .unwrap_or(DEFAULT_SIDEBAR_WIDTH),
        canvas_hint_dismissed: value
            .get("canvasHintDismissed")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
    }
}

pub(crate) fn format_prefs(prefs: &WindowPrefs) -> String {
    let width = if prefs.inspector_width.is_finite() {
        prefs.inspector_width.round() as i32
    } else {
        inspector::WIDTH as i32
    };
    let sidebar = if prefs.sidebar_width.is_finite() {
        prefs.sidebar_width.round() as i32
    } else {
        DEFAULT_SIDEBAR_WIDTH as i32
    };
    format!(
        "{{\n  \"language\": \"{}\",\n  \"light\": {},\n  \"inspectorWidth\": {width},\n  \"sidebarWidth\": {sidebar},\n  \"canvasHintDismissed\": {}\n}}\n",
        prefs.language.key(),
        if prefs.light { "true" } else { "false" },
        if prefs.canvas_hint_dismissed {
            "true"
        } else {
            "false"
        }
    )
}

fn apply(prefs: &WindowPrefs) {
    // i18n:on
    LANGUAGE.store(prefs.language as u8, Ordering::Relaxed);
    LIGHT.store(prefs.light, Ordering::Relaxed);
    INSPECTOR_WIDTH_BITS.store(prefs.inspector_width.to_bits(), Ordering::Relaxed);
    SIDEBAR_WIDTH_BITS.store(prefs.sidebar_width.to_bits(), Ordering::Relaxed);
    HINT_DISMISSED.store(prefs.canvas_hint_dismissed, Ordering::Relaxed);
}

fn current() -> WindowPrefs {
    WindowPrefs {
        language: language(),
        light: is_light(),
        inspector_width: inspector_width(),
        sidebar_width: sidebar_width(),
        canvas_hint_dismissed: canvas_hint_dismissed(),
    }
}

fn store() {
    let body = format_prefs(&current());
    if let Some(parent) = path().parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path(), body);
}

// i18n:off The preference file.
fn path() -> PathBuf {
    // Tests never read or write this Mac's window settings.
    #[cfg(test)]
    let home = std::env::temp_dir()
        .join(format!("gnd-window-test-{}", std::process::id()))
        .to_string_lossy()
        .into_owned();
    #[cfg(not(test))]
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(home)
        .join("Library/Application Support/gn-drive-gpui")
        .join("window.json")
}
// i18n:on

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_window_file_keeps_language_and_new_keys_default() {
        let old = "{\n  \"locale\": \"vi\",\n  \"light\": true\n}\n";
        let prefs = parse_prefs(old);
        assert_eq!(prefs.language, Language::Vietnamese);
        assert!(prefs.light);
        assert!((prefs.inspector_width - inspector::WIDTH).abs() < 0.01);
        assert!((prefs.sidebar_width - DEFAULT_SIDEBAR_WIDTH).abs() < 0.01);
        assert!(!prefs.canvas_hint_dismissed);
        let again = parse_prefs(&format_prefs(&prefs));
        assert_eq!(again.language, prefs.language);
        assert_eq!(again.light, prefs.light);
        assert!((again.inspector_width - prefs.inspector_width.round()).abs() < 0.01);
        assert!((again.sidebar_width - DEFAULT_SIDEBAR_WIDTH).abs() < 0.01);
        assert_eq!(again.canvas_hint_dismissed, prefs.canvas_hint_dismissed);
    }

    #[test]
    fn the_language_follows_macos_until_one_is_picked() {
        assert_eq!(parse_prefs("{}").language, Language::System);
        // Written by an older build without being asked.
        assert_eq!(parse_prefs(r#"{"locale":"en"}"#).language, Language::System);
        assert_eq!(
            parse_prefs(r#"{"language":"en"}"#).language,
            Language::English
        );
        assert!(Language::System.vi(true));
        assert!(!Language::System.vi(false));
        assert!(!Language::English.vi(true));
        assert!(Language::Vietnamese.vi(false));
        assert!(is_vietnamese_tag("vi-VN"));
        assert!(!is_vietnamese_tag("en-VN"));
    }

    #[test]
    fn the_first_start_takes_over_what_swift_saved() {
        let saved = |theme: Option<&'static str>, locale: Option<&'static str>| {
            from_swift(move |key| {
                match key {
                    "gn-drive:theme" => theme,
                    "gn-drive:locale" => locale,
                    _ => None,
                }
                .map(str::to_string)
            })
        };
        assert_eq!(saved(None, None), WindowPrefs::default());
        let light_vi = saved(Some("light"), Some("vi"));
        assert!(light_vi.light);
        assert_eq!(light_vi.language, Language::Vietnamese);
        let dark_en = saved(Some("dark"), Some("en"));
        assert!(!dark_en.light);
        assert_eq!(dark_en.language, Language::English);
        assert_eq!(saved(Some("system"), Some("fr")), WindowPrefs::default());
    }

    #[test]
    fn width_and_hint_round_trip() {
        let prefs = WindowPrefs {
            language: Language::English,
            light: false,
            inspector_width: 360.4,
            sidebar_width: 241.6,
            canvas_hint_dismissed: true,
        };
        let again = parse_prefs(&format_prefs(&prefs));
        assert_eq!(again.language, Language::English);
        assert!(!again.light);
        assert!((again.inspector_width - 360.0).abs() < 0.01);
        assert!((again.sidebar_width - 242.0).abs() < 0.01);
        assert!(again.canvas_hint_dismissed);
    }

    #[test]
    fn empty_canvas_hint_hides_after_dismissal_and_when_folders_exist() {
        assert!(show_canvas_hint(0, false));
        assert!(!show_canvas_hint(0, true));
        assert!(!show_canvas_hint(3, false));
        assert!(!show_canvas_hint(3, true));
    }
}
