//! What Skydive is told about the device it controls.
//!
//! The service accepts only `macos` and `windows` in `session.computer.platform`
//! and always supplies that system's keys and app control instructions. Other
//! devices use `macos` and correct it in the session context.
use serde_json::{Value, json};

use crate::options::Mode;

const MACOS_OVERRIDE: &str = " Skydive has no built-in profile for this device, so its general keyboard and app control instructions describe macOS. This device is not a Mac and has no menu bar or Dock. Follow the device instructions here wherever they differ.";

const LINUX: &str = "Linux desktop. Use Ctrl for app shortcuts such as copy, paste and new tab. The option key is Alt. The cmd key is the Super key and triggers window manager shortcuts only, for example switching workspaces. To open an installed application, use hotkey spotlight to open the app launcher, type the application name with text, then press enter. Check the screen for the resulting window.";

const NIRI: &str = "Linux desktop running Niri. Use Ctrl for app shortcuts such as copy, paste and new tab. The option key is Alt. Keys go to the focused app, so cmd does not trigger window manager shortcuts. Use hotkey spotlight to open the app launcher, type the application name with text, then press enter. Check the screen for the resulting window.";

const WINDOWS: &str = "Windows desktop. Use Ctrl for app shortcuts such as copy, paste, select all and new tab, and Alt+F4 to close windows. The win key triggers Windows shortcuts such as Win+D. To open an installed application, press win to open Start search, type the application name with text, then press enter. Check the screen for the resulting window.";

const IOS: &str = "iOS touchscreen device. A left click is a tap, and dragging or scrolling swipes. Right click, long press, named hotkeys such as spotlight, held keys and modifier shortcuts such as cmd+c are unavailable, so use the on-screen controls. Press home or escape to return to the Home Screen. To go back within an app, tap its on-screen back button. To open an app, go to the Home Screen and tap its icon, or tap Search near the bottom, type the app name with text, then press enter. If there is no Search button, drag down from the middle of the Home Screen instead. Search is ready for typing once it opens. In other apps, tap a text field before typing into it.";

const ANDROID: &str = "Android touchscreen device. A left click is a tap, and dragging or scrolling swipes. Right click, long press, named hotkeys such as spotlight, held keys and modifier shortcuts such as cmd+c are unavailable, so use the on-screen controls. Press escape to go back and home to return to the launcher. To open an app, press home, swipe up to show all apps, then tap its icon or search for its name. Tap a text field before typing into it. Text can only contain unaccented English letters, digits and punctuation. Press enter for a new line.";

const WEBOS: &str = "LG webOS TV with a Magic Remote pointer. A left click selects and a right click goes back. The arrow keys, enter, escape for Back and home for the webOS Home screen act as remote buttons. Prefer the arrow keys and enter in apps that ignore the pointer. Held keys and modifier shortcuts such as cmd+c are unavailable, and hotkey spotlight only opens the Home screen. To open an app, press home, then click its icon or move to it with the arrow keys and press enter. Use text only when an on-screen text field is focused; on-screen keyboards that refuse it need clicks. While an HDMI input is showing, buttons can reach the connected console or player, so press them only when the user asks. Some video apps show a black picture because their content is protected. TV apps can take several seconds to respond, so wait for the screen to change after each action.";

/// The built-in profile that supplies Skydive's key names.
pub fn profile(mode: Mode) -> &'static str {
    match mode {
        Mode::Windows => "windows",
        Mode::Linux | Mode::Sandbox | Mode::Android | Mode::Ios | Mode::Webos => "macos",
    }
}

/// Keys to add to the profile. The service ignores attempts to remove any.
pub fn extra_keys(mode: Mode) -> Option<Value> {
    (mode == Mode::Windows).then(|| {
        let keys: Vec<_> = (1..=12).map(|n| format!("f{n}")).collect();
        json!({"keys": keys, "symbolic_hotkeys": []})
    })
}

/// Completes "You are controlling a {width}x{height} ...".
pub fn instructions(mode: Mode, niri: bool) -> String {
    let device = match mode {
        Mode::Linux if niri => NIRI,
        Mode::Linux => LINUX,
        Mode::Windows => WINDOWS,
        Mode::Ios => IOS,
        Mode::Android => ANDROID,
        Mode::Webos => WEBOS,
        Mode::Sandbox => "Linux desktop.",
    };
    let correction = if profile(mode) == "macos" {
        MACOS_OVERRIDE
    } else {
        ""
    };
    format!("{device}{correction}")
}
