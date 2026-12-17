const TOKENS: &str = "../../ui/design/desktop/tokens.css";

macro_rules! app_commands {
    ($($command:ident),* $(,)?) => {
        /// The app's own commands, each refused to a webview whose capability does not name it.
        const COMMANDS: &[&str] = &[$(stringify!($command)),*];
    };
}

include!("app_commands.rs");

fn token(tokens: &str, name: &str) -> String {
    let declared = format!("--{name}:");
    let start = tokens.find(&declared).unwrap_or_else(|| panic!("{TOKENS} declares --{name}")) + declared.len();
    let value = &tokens[start..];
    value[..value.find(';').unwrap_or_else(|| panic!("--{name} ends with ;"))].trim().to_string()
}

/// Whether `color` is `#` and 6 or 8 hex digits, the spelling the window's color parser takes.
fn is_hex(color: &str) -> bool {
    color
        .strip_prefix('#')
        .is_some_and(|digits| [6, 8].contains(&digits.len()) && digits.chars().all(|digit| digit.is_ascii_hexdigit()))
}

fn main() {
    println!("cargo:rerun-if-changed={TOKENS}");
    let tokens = std::fs::read_to_string(TOKENS).expect("read the desktop tokens");
    // The window paints --bg before the UI loads, so launch never flashes another color.
    let bg = token(&tokens, "bg");
    let (light, dark) = bg
        .strip_prefix("light-dark(")
        .and_then(|pair| pair.strip_suffix(')'))
        .and_then(|pair| pair.split_once(','))
        .map(|(light, dark)| (light.trim(), dark.trim()))
        .filter(|(light, dark)| is_hex(light) && is_hex(dark))
        .unwrap_or_else(|| panic!("--bg is light-dark(#rrggbb,#rrggbb), not {bg}"));
    println!("cargo:rustc-env=OCTOPUS_BG_LIGHT={light}");
    println!("cargo:rustc-env=OCTOPUS_BG_DARK={dark}");
    // The traffic lights center on the title bar, which keeps its height at every zoom.
    let chrome = token(&tokens, "chrome-h");
    println!("cargo:rustc-env=OCTOPUS_CHROME_H={}", chrome.strip_suffix("px").expect("--chrome-h is in px"));
    let commands = tauri_build::AppManifest::new().commands(COMMANDS);
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(commands)).expect("build the app");
}
