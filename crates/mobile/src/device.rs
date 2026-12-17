//! What the phone's OS keeps and shows for the app.

use anyhow::Context;
use octopus_client::account::KeyStore;
use octopus_proto::device::DeviceKey;
use octopus_shell::microphone::Access;
use tauri::AppHandle;

/// The device key, kept by the OS for this device alone.
pub struct Keys(AppHandle);

impl KeyStore for Keys {
    fn load(&self) -> anyhow::Result<Option<Vec<u8>>> {
        os::kept(&self.0)
    }

    fn keep(&self, seeds: &[u8]) -> anyhow::Result<()> {
        os::keep(&self.0, seeds).context("keep the device key")
    }
}

/// Where the OS keeps the device key, holding one made on the first launch. A launch that makes one, the first or one
/// after a backup restored the app's files onto another device, runs `before_making` first, so a launch that dies
/// between the two runs it again.
pub fn keys(app: &AppHandle, before_making: impl FnOnce() -> anyhow::Result<()>) -> anyhow::Result<Keys> {
    let keys = Keys(app.clone());
    if keys.load()?.is_none() {
        before_making()?;
        keys.keep(DeviceKey::generate().seeds())?;
    }
    Ok(keys)
}

pub use os::name;

/// How far the status bar, the display's cutout and the navigation bar reach over the page, in CSS pixels.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Insets {
    pub top: f64,
    pub left: f64,
    pub right: f64,
    pub bottom: f64,
}

/// The page's insets where its webview leaves them out of the safe area, read again whenever the page resizes. Async,
/// so the OS answers on its own thread while this one waits.
#[tauri::command]
pub(crate) async fn phone_insets(app: AppHandle) -> Result<Option<Insets>, String> {
    os::insets(&app).map_err(|error| format!("{error:#}"))
}

/// Opens this app's page of the OS's settings, where a denied microphone is granted.
#[tauri::command]
pub(crate) fn phone_settings(app: AppHandle) -> Result<(), String> {
    os::settings(&app).map_err(|error| format!("{error:#}"))
}

#[tauri::command]
pub(crate) async fn phone_back_pops(app: AppHandle, pops: bool) -> Result<(), String> {
    os::back_pops(&app, pops).map_err(|error| format!("{error:#}"))
}

/// Whether the phone may record, asking the user the first time and waiting for the answer.
pub fn microphone(app: &AppHandle) -> Result<Access, String> {
    match os::microphone(app) {
        Ok(true) => Ok(Access::Granted),
        Ok(false) => Ok(Access::Denied),
        Err(error) => Err(format!("{error:#}")),
    }
}

#[cfg(target_os = "ios")]
mod os {
    use anyhow::{Context, anyhow};
    use objc2::MainThreadMarker;
    use objc2_ui_kit::UIDevice;
    use security_framework::access_control::{ProtectionMode, SecAccessControl};
    use security_framework::passwords::{PasswordOptions, generic_password, set_generic_password_options};
    use tauri::AppHandle;

    const ACCOUNT: &str = "device-key-2";
    const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

    fn device_key(app: &AppHandle) -> PasswordOptions {
        PasswordOptions::new_generic_password(&app.config().identifier, ACCOUNT)
    }

    pub fn kept(app: &AppHandle) -> anyhow::Result<Option<Vec<u8>>> {
        match generic_password(device_key(app)) {
            Ok(seeds) => Ok(Some(seeds)),
            Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(None),
            Err(error) => Err(anyhow!("read the device key from the Keychain: {error}")),
        }
    }

    /// Readable once the phone has been unlocked since it started, and never restored onto another device.
    pub fn keep(app: &AppHandle, seeds: &[u8]) -> anyhow::Result<()> {
        let mut options = device_key(app);
        let protection = Some(ProtectionMode::AccessibleAfterFirstUnlockThisDeviceOnly);
        options.set_access_control(SecAccessControl::create_with_protection(protection, 0)?);
        set_generic_password_options(seeds, options).context("write the device key to the Keychain")
    }

    pub fn name(_: &AppHandle) -> anyhow::Result<String> {
        let main = MainThreadMarker::new().context("UIKit reports the device's name on the main thread")?;
        Ok(UIDevice::currentDevice(main).name().to_string())
    }

    #[allow(unsafe_code, reason = "UIKit's settings URL is an extern static and opening a URL has no safe binding")]
    pub fn settings(app: &AppHandle) -> anyhow::Result<()> {
        use objc2_foundation::{NSDictionary, NSURL};
        use objc2_ui_kit::{UIApplication, UIApplicationOpenSettingsURLString};

        app.run_on_main_thread(|| {
            let main = MainThreadMarker::new().expect("the main thread runs this");
            // SAFETY: UIKit keeps the settings URL string for the app's life, and the options are the empty dictionary.
            unsafe {
                let url = NSURL::URLWithString(UIApplicationOpenSettingsURLString)
                    .expect("UIKit's settings URL string is a URL");
                UIApplication::sharedApplication(main).openURL_options_completionHandler(
                    &url,
                    &NSDictionary::new(),
                    None,
                );
            }
        })
        .context("open the settings on the main thread")
    }

    /// WebKit reports the safe area to CSS itself.
    pub fn insets(_: &AppHandle) -> anyhow::Result<Option<super::Insets>> {
        Ok(None)
    }

    /// The page follows its own edge swipe.
    pub fn back_pops(_: &AppHandle, _: bool) -> anyhow::Result<()> {
        Ok(())
    }

    /// Once granted, the audio session records as well as plays, which capturing needs, beside whatever else plays.
    #[allow(unsafe_code, reason = "AVFAudio's shared instances and their calls have no safe binding")]
    pub fn microphone(_: &AppHandle) -> anyhow::Result<bool> {
        use block2::RcBlock;
        use objc2::runtime::Bool;
        use objc2_avf_audio::{
            AVAudioApplication, AVAudioApplicationRecordPermission, AVAudioSession, AVAudioSessionCategoryOptions,
            AVAudioSessionCategoryPlayAndRecord,
        };

        // SAFETY: the shared application and session live for the app, and each call is made as AVFAudio documents.
        unsafe {
            let granted = match AVAudioApplication::sharedInstance().recordPermission() {
                AVAudioApplicationRecordPermission::Granted => true,
                AVAudioApplicationRecordPermission::Denied => false,
                _ => {
                    let (answer, answered) = std::sync::mpsc::channel();
                    let reply = RcBlock::new(move |granted: Bool| {
                        let _asker_gone = answer.send(granted.as_bool());
                    });
                    AVAudioApplication::requestRecordPermissionWithCompletionHandler(&reply);
                    answered.recv().context("the microphone prompt went unanswered")?
                }
            };
            if granted {
                let session = AVAudioSession::sharedInstance();
                let category =
                    AVAudioSessionCategoryPlayAndRecord.context("AVFAudio names no play-and-record category")?;
                session
                    .setCategory_withOptions_error(category, AVAudioSessionCategoryOptions::MixWithOthers)
                    .map_err(|error| anyhow!("let the audio session record: {error}"))?;
                session.setActive_error(true).map_err(|error| anyhow!("start the audio session: {error}"))?;
            }
            Ok(granted)
        }
    }
}

#[cfg(target_os = "android")]
mod os {
    use anyhow::{Context, anyhow};
    use base64::Engine;
    use std::sync::Arc;

    use base64::engine::general_purpose::STANDARD;
    use octopus_shell::client_menu::Appearance;
    use octopus_shell::ui::UiStore;
    use serde::de::IgnoredAny;
    use serde::{Deserialize, Serialize};
    use tauri::plugin::{PluginHandle, TauriPlugin};
    use tauri::{AppHandle, Manager, Wry};

    /// The Kotlin `DevicePlugin`, every Android call's way to the OS.
    struct DevicePlugin(PluginHandle<Wry>);

    pub fn plugin() -> TauriPlugin<Wry> {
        tauri::plugin::Builder::new("device")
            .setup(|app, api| {
                app.manage(DevicePlugin(api.register_android_plugin("com.noi.octopus", "DevicePlugin")?));
                Ok(())
            })
            .build()
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Kept {
        seeds: Option<String>,
    }

    #[derive(Serialize)]
    struct Keep<'a> {
        seeds: &'a str,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Named {
        name: String,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Answered {
        granted: bool,
    }

    pub fn settings(app: &AppHandle) -> anyhow::Result<()> {
        run::<IgnoredAny>(app, "settings", ()).context("open the app's settings")?;
        Ok(())
    }

    pub fn microphone(app: &AppHandle) -> anyhow::Result<bool> {
        let answered: Answered = run(app, "microphone", ()).context("ask for the microphone")?;
        Ok(answered.granted)
    }

    pub fn run<T: serde::de::DeserializeOwned>(
        app: &AppHandle,
        command: &str,
        args: impl Serialize,
    ) -> anyhow::Result<T> {
        Ok(app.state::<DevicePlugin>().0.run_mobile_plugin(command, args)?)
    }

    #[derive(Serialize)]
    struct Pops {
        pops: bool,
    }

    /// The system back gesture and button pop the page's top screen or sheet, handing their progress to the page.
    pub fn back_pops(app: &AppHandle, pops: bool) -> anyhow::Result<()> {
        run::<IgnoredAny>(app, "backPops", Pops { pops }).context("hand the system back to the page")?;
        Ok(())
    }

    pub fn kept(app: &AppHandle) -> anyhow::Result<Option<Vec<u8>>> {
        let kept: Kept = run(app, "kept", ()).context("open the sealed device key")?;
        kept.seeds
            .map(|seeds| STANDARD.decode(seeds).map_err(|error| anyhow!("the sealed device key: {error}")))
            .transpose()
    }

    pub fn keep(app: &AppHandle, seeds: &[u8]) -> anyhow::Result<()> {
        let seeds = STANDARD.encode(seeds);
        run::<IgnoredAny>(app, "keep", Keep { seeds: &seeds }).context("seal the device key")?;
        Ok(())
    }

    pub fn name(app: &AppHandle) -> anyhow::Result<String> {
        let named: Named = run(app, "name", ()).context("read the device's name")?;
        Ok(named.name)
    }

    pub fn insets(app: &AppHandle) -> anyhow::Result<Option<super::Insets>> {
        Ok(Some(run(app, "insets", ()).context("read the page's insets")?))
    }

    #[derive(Serialize)]
    struct Bars {
        appearance: Appearance,
    }

    /// Draws the system bars' icons for `appearance` off the calling thread, which may be the one Android draws on.
    fn show_bars(app: &AppHandle, appearance: Appearance) {
        let app = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            if let Err(error) = run::<IgnoredAny>(&app, "bars", Bars { appearance }) {
                eprintln!("octopus app: draw the system bars for the {appearance:?} appearance: {error}");
            }
        });
    }

    /// The system bars' icons read against the page in whichever appearance the client menu picks.
    pub fn follow_appearance(app: &tauri::App) {
        let ui = Arc::clone(app.state::<Arc<UiStore>>().inner());
        let handle = app.handle().clone();
        show_bars(&handle, ui.native().appearance);
        ui.follow(move |before, after| {
            if before.appearance != after.appearance {
                show_bars(&handle, after.appearance);
            }
            Ok(())
        });
    }
}

#[cfg(target_os = "android")]
pub use os::{follow_appearance, plugin, run};
