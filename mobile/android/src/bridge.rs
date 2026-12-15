//! JNI callbacks, Activity actions, and Android gateway host bridge.
use super::*;
use crate::gateway::{GATEWAY, GatewayHost, ServiceState};
use jni::{
    EnvUnowned, JavaVM, jni_sig, jni_str,
    objects::{Global, JClass, JObject, JString},
};
use paxri_config::shortcuts::{ALT, CTRL, META, SHIFT};
use std::sync::{
    LazyLock, Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};

pub(crate) static ACTIVITY_VISIBLE: LazyLock<tokio::sync::watch::Sender<bool>> =
    LazyLock::new(|| tokio::sync::watch::channel(false).0);
static BACKGROUNDED_AT: LazyLock<Mutex<Option<std::time::Instant>>> =
    LazyLock::new(|| Mutex::new(None));
pub(crate) static NATIVE_LIB_DIR: OnceLock<std::path::PathBuf> = OnceLock::new();
static GATEWAY_JVM: OnceLock<JavaVM> = OnceLock::new();
static CONNECTION_SERVICE_CLASS: OnceLock<Global<JClass<'static>>> = OnceLock::new();

pub(crate) fn take_background_duration() -> Option<std::time::Duration> {
    BACKGROUNDED_AT
        .lock()
        .unwrap()
        .take()
        .map(|since| since.elapsed())
}

pub(crate) struct AndroidGatewayHost;

impl GatewayHost for AndroidGatewayHost {
    fn sync_service(&self, state: ServiceState) {
        let (Some(vm), Some(service_class)) = (GATEWAY_JVM.get(), CONNECTION_SERVICE_CLASS.get())
        else {
            return;
        };
        let result = vm.attach_current_thread(|env: &mut jni::Env| {
            env.call_static_method(
                service_class,
                jni_str!("syncGatewayState"),
                jni_sig!("(ZZZII)V"),
                &[
                    state.running.into(),
                    state.background_service.into(),
                    state.screen_off_keep_alive.into(),
                    (state.connected_count as i32).into(),
                    (state.paired_count as i32).into(),
                ],
            )?;
            Ok::<_, jni::errors::Error>(())
        });
        if let Err(error) = result {
            log::warn!("Synchronizing Android gateway service: {error}");
        }
    }
}

// Package discovery also runs before GPUI starts and on gateway worker threads.
static TERMUX_STATE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

pub(crate) fn termux_state() -> TermuxState {
    decode_termux_state(TERMUX_STATE.load(Ordering::Acquire))
}

fn decode_termux_state(state: i32) -> TermuxState {
    match state {
        0 => TermuxState::Missing,
        2 => TermuxState::NeedsPermission,
        3 => TermuxState::Granted,
        _ => TermuxState::Unsupported,
    }
}

fn has_termux() -> bool {
    matches!(termux_state(), TermuxState::NeedsPermission | TermuxState::Granted)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_PaxriActivity_termuxStateChanged(
    _env: EnvUnowned, _class: JClass, state: i32,
) {
    if TERMUX_STATE.swap(state, Ordering::AcqRel) != state {
        post(Update::TermuxStateChanged(decode_termux_state(state)));
    }
}

pub(crate) fn launch_termux(port: u16, ticket: &str) -> anyhow::Result<()> {
    let (Some(vm), Some(service)) = (GATEWAY_JVM.get(), CONNECTION_SERVICE_CLASS.get()) else {
        anyhow::bail!("Android gateway is not ready");
    };
    let code = vm.attach_current_thread(|env: &mut jni::Env| {
        let secret = env.new_string(ticket)?;
        env.call_static_method(service, jni_str!("launchTermux"),
            jni_sig!("(ILjava/lang/String;)I"), &[(port as i32).into(), (&secret).into()])?.i()
    })?;
    match code {
        0 => Ok(()),
        1 => anyhow::bail!("Install a Termux build that supports RUN_COMMAND and open it once"),
        2 => anyhow::bail!("Grant Termux access on the phone in Paxri Settings → Terminal"),
        _ => anyhow::bail!("Android could not start Termux. Allow background autostart for Termux or open it on the phone and retry."),
    }
}

pub(crate) fn monitor_bypass_networks(enabled: bool) {
    let (Some(vm), Some(service)) = (GATEWAY_JVM.get(), CONNECTION_SERVICE_CLASS.get()) else { return };
    if let Err(error) = vm.attach_current_thread(|env: &mut jni::Env| {
        env.call_static_method(service, jni_str!("monitorBypassNetworks"), jni_sig!("(Z)V"), &[enabled.into()])?;
        Ok::<_, jni::errors::Error>(())
    }) { log::warn!("Observing Android networks: {error}"); }
}

fn set_secondary_network_demand(needed: bool) {
    let (Some(vm), Some(service)) = (GATEWAY_JVM.get(), CONNECTION_SERVICE_CLASS.get()) else { return };
    if let Err(error) = vm.attach_current_thread(|env: &mut jni::Env| {
        env.call_static_method(service, jni_str!("setSecondaryNetworkDemand"), jni_sig!("(Z)V"), &[needed.into()])?;
        Ok::<_, jni::errors::Error>(())
    }) { log::warn!("Updating Android secondary network demand: {error}"); }
}

fn network_lookup(handle: u64, host: &str) -> Vec<std::net::IpAddr> {
    let (Some(vm), Some(service)) = (GATEWAY_JVM.get(), CONNECTION_SERVICE_CLASS.get()) else { return Vec::new() };
    vm.attach_current_thread(|env: &mut jni::Env| {
        let host = env.new_string(host)?;
        let value = env.call_static_method(service, jni_str!("resolveOnNetwork"),
            jni_sig!("(JLjava/lang/String;)Ljava/lang/String;"), &[(handle as i64).into(), (&host).into()])?.l()?;
        let ips: JString = env.cast_local::<JString>(value)?;
        Ok::<_, jni::errors::Error>(ips.to_string().lines().filter_map(|s| s.parse().ok()).collect())
    }).unwrap_or_default()
}

fn system_proxy(target: &paxri_config::Url) -> Option<paxri_config::Url> {
    let (vm, service) = (GATEWAY_JVM.get()?, CONNECTION_SERVICE_CLASS.get()?);
    vm.attach_current_thread(|env: &mut jni::Env| {
        let url = env.new_string(target.as_str())?;
        let value = env.call_static_method(service, jni_str!("systemProxy"),
            jni_sig!("(Ljava/lang/String;)Ljava/lang/String;"), &[(&url).into()])?.l()?;
        let proxy: JString = env.cast_local::<JString>(value)?;
        Ok::<_, jni::errors::Error>(proxy.to_string().parse().ok())
    }).ok().flatten()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_BypassNetworks_systemRouteChanged(_env: EnvUnowned, _class: JClass) {
    paxri_native::android_network::system_changed();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_BypassNetworks_secondaryNetworkUnavailable(_env: EnvUnowned, _class: JClass) {
    paxri_native::android_network::mark_secondary_unavailable();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_BypassNetworks_networksChanged(
    mut env: EnvUnowned, _class: JClass, networks: JString,
) {
    env.with_env(|_| {
        paxri_native::android_network::update(&networks.to_string());
        Ok::<_, jni::errors::Error>(())
    }).resolve::<jni::errors::ThrowRuntimeExAndDefault>();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_PaxriActivity_initGatewayBridge(
    mut env: EnvUnowned,
    _class: JClass,
    service_class: JClass,
    native_dir: JString,
) {
    env.with_env(|env| {
        let _ = NATIVE_LIB_DIR.set(native_dir.to_string().into());
        paxri_native::android_network::set_lookup(network_lookup);
        paxri_native::android_network::set_secondary_interface_demand(set_secondary_network_demand);
        paxri_native::android_network::set_android_proxy_selector(system_proxy);
        let vm = env.get_java_vm()?;
        let _ = GATEWAY_JVM.set(vm);
        let _ = paxri_config::shell::TERMUX_INSTALLED.set(has_termux);
        if CONNECTION_SERVICE_CLASS.get().is_none() {
            let global = env.new_global_ref(&service_class)?;
            let _ = CONNECTION_SERVICE_CLASS.set(global);
        }
        Ok::<_, jni::errors::Error>(())
    })
    .resolve::<jni::errors::ThrowRuntimeExAndDefault>();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_ConnectionService_networkChanged(
    _env: EnvUnowned,
    _class: JClass,
) {
    GATEWAY.trigger_network_refresh();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_ConnectionService_stopRequested(
    _env: EnvUnowned,
    _class: JClass,
) {
    GATEWAY.stop();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_ConnectionService_taskRemoved(
    _env: EnvUnowned,
    _class: JClass,
) {
    GATEWAY.on_task_removed();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_PaxriActivity_activityFinishing(
    _env: EnvUnowned,
    _class: JClass,
) {
    GATEWAY.on_activity_finishing();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_PaxriActivity_termuxCheckResult(
    _env: EnvUnowned, _class: JClass, id: i64, status: i32,
) {
    post(Update::TermuxCheck { id, status });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_PaxriActivity_termuxAccessResult(
    _env: EnvUnowned, _class: JClass, select: bool, granted: bool,
) {
    post(Update::TermuxAccess { select, granted });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_PaxriActivity_platformPermissionsChanged(
    _env: EnvUnowned,
    _class: JClass,
    unrestricted: bool,
    resumed: bool,
) {
    post(Update::PlatformPermissions { unrestricted, resumed });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_PaxriActivity_activityVisibilityChanged(
    _env: EnvUnowned,
    _class: JClass,
    visible: bool,
) {
    let changed = ACTIVITY_VISIBLE.send_if_modified(|old| {
        let changed = *old != visible;
        *old = visible;
        changed
    });
    if changed {
        if visible {
            GATEWAY.sync_host();
            post(Update::Resumed);
        } else {
            *BACKGROUNDED_AT.lock().unwrap() = Some(std::time::Instant::now());
        }
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct DeviceName {
    pub(crate) custom: String,
    pub(crate) system: String,
}

impl DeviceName {
    pub(crate) fn effective(&self) -> String {
        clean_device_name(if self.custom.is_empty() {
            &self.system
        } else {
            &self.custom
        })
    }
}

pub(crate) static DEVICE_NAME: LazyLock<tokio::sync::watch::Sender<DeviceName>> =
    LazyLock::new(|| {
        tokio::sync::watch::channel(DeviceName {
            custom: String::new(),
            system: "Android".into(),
        })
        .0
    });

fn clean_device_name(name: &str) -> String {
    let mut text: String = name.chars().filter(|c| !c.is_control()).collect();
    text.truncate(text.floor_char_boundary(256));
    text.trim().to_owned()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_PaxriActivity_deviceNameChanged(
    mut env: EnvUnowned,
    _class: JClass,
    system: JString,
) {
    env.with_env(|_| {
        let system = clean_device_name(&system.to_string());
        let system = if system.is_empty() { "Android".into() } else { system };
        if DEVICE_NAME.send_if_modified(|current| {
            if current.system == system { return false; }
            current.system = system;
            true
        }) {
            post(Update::DeviceNameChanged);
        }
        Ok::<_, jni::errors::Error>(())
    })
    .resolve::<jni::errors::ThrowRuntimeExAndDefault>();
}

// Android dispatches hardware keys on the Activity thread, before GPUI or the IME.
pub(crate) static HARDWARE_CONTROLS: LazyLock<Mutex<TerminalControls>> =
    LazyLock::new(Mutex::default);
pub(crate) static BRIDGE: Mutex<Option<Sender<Update>>> = Mutex::new(None);
pub(crate) static SYSTEM_UI_REM: Mutex<f32> = Mutex::new(16.);
pub(crate) static BACK_INSETS: Mutex<Option<[f32; 2]>> = Mutex::new(None);
pub(crate) static KEYBOARD_EDGE: Mutex<Option<f32>> = Mutex::new(None);
pub(crate) static EDGES: Mutex<[f32; 4]> = Mutex::new([0.; 4]);
pub(crate) static CAN_GO_BACK: AtomicBool = AtomicBool::new(false);

pub(crate) fn post(event: Update) {
    if let Some(tx) = BRIDGE.lock().unwrap().as_ref() {
        let _ = tx.try_send(event);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_PaxriActivity_initVerifier(
    mut env: EnvUnowned,
    _class: JClass,
    app: JObject,
) {
    env.with_env(|env| rustls_platform_verifier::android::init_with_env(env, app))
        .resolve::<jni::errors::ThrowRuntimeExAndDefault>();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_PairingScannerActivity_isInvitation(
    mut env: EnvUnowned,
    _class: JClass,
    code: JString,
) -> bool {
    env.with_env(|_| {
        let valid = paxri_native::gateway::pairing::Invitation::parse(&code.to_string()).is_ok();
        Ok::<_, jni::errors::Error>(valid)
    })
    .resolve::<jni::errors::ThrowRuntimeExAndDefault>()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_PaxriActivity_submitCode(
    mut env: EnvUnowned,
    _class: JClass,
    code: JString,
) {
    env.with_env(|_| {
        post(Update::PairCode(code.to_string()));
        Ok::<_, jni::errors::Error>(())
    })
    .resolve::<jni::errors::ThrowRuntimeExAndDefault>();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_PaxriActivity_composingTextChanged(
    mut env: EnvUnowned,
    _class: JClass,
    id: i64,
    text: JString,
    start: i32,
    end: i32,
) {
    env.with_env(|_| {
        post(Update::Composing {
            id: id as u64,
            text: text.to_string(),
            selection: start.max(0) as usize..end.max(0) as usize,
        });
        Ok::<_, jni::errors::Error>(())
    })
    .resolve::<jni::errors::ThrowRuntimeExAndDefault>();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_PaxriActivity_systemTextSizeChanged(
    _env: EnvUnowned,
    _class: JClass,
    size: f32,
) {
    if size.is_finite() && size > 0. {
        *SYSTEM_UI_REM.lock().unwrap() = size;
        post(Update::DisplayChanged);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_PaxriActivity_insetsChanged(
    _env: EnvUnowned,
    _class: JClass,
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
    back_left: f32,
    back_right: f32,
) {
    *BACK_INSETS.lock().unwrap() = Some([back_left, back_right]);
    *EDGES.lock().unwrap() = [left, top, right, bottom];
    post(Update::DisplayChanged);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_PaxriActivity_terminalShortcut(
    mut env: EnvUnowned,
    activity: JObject,
    session: i64,
    modifiers: i32,
    key: JString,
    has_selection: bool,
) -> bool {
    env.with_env(|env| {
        let name = key.to_string();
        let bits = modifiers as u8;
        let key = Keystroke {
            modifiers: Modifiers {
                control: bits & CTRL != 0,
                alt: bits & ALT != 0,
                shift: bits & SHIFT != 0,
                platform: bits & META != 0,
                ..Default::default()
            },
            key: name.to_ascii_lowercase(),
            key_char: (name.len() == 1).then_some(name),
        };
        let action = keys::local_action(&key, &HARDWARE_CONTROLS.lock().unwrap());
        let local = match action {
            Some(TerminalAction::Copy) => has_selection,
            Some(_) => true,
            None => false,
        };
        // Route PTY control bytes before the focused Android editor can consume them.
        if !local
            && ((action.is_none() && !key.modifiers.control) || keys::sequence(&key, false).is_none())
        {
            return Ok(false);
        }
        if action == Some(TerminalAction::Paste) {
            env.call_method(
                &activity,
                jni_str!("finishTerminalComposition"),
                jni_sig!("()V"),
                &[],
            )?;
        }
        post(Update::Shortcut(session as u64, key, action));
        Ok::<_, jni::errors::Error>(true)
    })
    .resolve::<jni::errors::ThrowRuntimeExAndDefault>()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_PaxriActivity_goBack(
    _env: EnvUnowned,
    _class: JClass,
) -> bool {
    let open = CAN_GO_BACK.load(Ordering::Acquire);
    if open {
        post(Update::Close);
    }
    open
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_PaxriActivity_backStarted(
    _env: EnvUnowned,
    _class: JClass,
) {
    if CAN_GO_BACK.load(Ordering::Acquire) {
        post(Update::BackStarted);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_PaxriActivity_backProgressed(
    _env: EnvUnowned,
    _class: JClass,
    progress: f32,
) {
    if CAN_GO_BACK.load(Ordering::Acquire) {
        post(Update::BackProgressed(progress.clamp(0., 1.)));
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_PaxriActivity_backCancelled(
    _env: EnvUnowned,
    _class: JClass,
) {
    post(Update::BackCancelled);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_PaxriActivity_terminalKey(
    mut env: EnvUnowned,
    _class: JClass,
    session: i64,
    text: JString,
    named: bool,
) {
    env.with_env(|_| {
        post(Update::Key {
            id: session as u64,
            value: text.to_string(),
            named,
        });
        Ok::<_, jni::errors::Error>(())
    })
    .resolve::<jni::errors::ThrowRuntimeExAndDefault>();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_PaxriActivity_keyboardEdge(
    _env: EnvUnowned, _class: JClass, bottom: f32,
) {
    *KEYBOARD_EDGE.lock().unwrap() = (bottom >= 0.).then_some(bottom);
    post(Update::DisplayChanged);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_PaxriActivity_compositionFlushed(
    _env: EnvUnowned, _class: JClass, id: i64, token: i64,
) {
    post(Update::Flushed(id as u64, token));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_PaxriActivity_cancelContacts(
    _env: EnvUnowned, _class: JClass,
) {
    post(Update::CancelContacts);
}

#[derive(Clone, Copy)]
pub(crate) enum ActivityAction<'a> {
    Toast(&'a str),
    Scan,
    PairingReady,
    OpenBatterySettings,
    CheckTermux(i64),
    TermuxAccess(bool),
    OpenTermux,
    OpenTermuxSettings,
    HardwareText(u64, &'a str),
    BackEnabled(bool),
    Appearance(bool),
    AppTheme(theme::Appearance),
    TouchArea(&'a touch::TouchArea),
    Haptic(i32),
    Flush(u64, i64, bool),
    SelectionHandles(u64, [i32; 5], bool),
    StopFling(u64),
    ShowTerminalKeyboard(u64),
    OpenUrl(&'a str),
    InstallUpdate(&'a str),
    TerminalBell,
}

pub(crate) fn system_locales() -> Option<String> {
    gpui_mobile::android::jni::with_env(|env| {
        let list = env
            .call_static_method(
                jni_str!("android/os/LocaleList"),
                jni_str!("getDefault"),
                jni_sig!("()Landroid/os/LocaleList;"),
                &[],
            )
            .and_then(|value| value.l())
            .map_err(|e| e.to_string())?;
        let tags = env
            .call_method(
                &list,
                jni_str!("toLanguageTags"),
                jni_sig!("()Ljava/lang/String;"),
                &[],
            )
            .and_then(|value| value.l())
            .map_err(|e| e.to_string())?;
        Ok(gpui_mobile::android::jni::get_string(env, &tags))
    })
    .ok()
    .filter(|tags| !tags.is_empty())
}

pub(crate) fn load_battery_unrestricted(app: &AndroidApp) -> bool {
    gpui_mobile::android::jni::with_env(|env| {
        let raw = app.activity_as_ptr().cast();
        let activity =
            unsafe { env.as_cast_raw::<Global<JObject>>(&raw) }.map_err(|e| e.to_string())?;
        env.call_method(
            activity,
            jni_str!("isBatteryUnrestricted"),
            jni_sig!("()Z"),
            &[],
        )
        .and_then(|value| value.z())
        .map_err(|e| e.to_string())
    })
    .unwrap_or(false)
}

// Persist the preference, not the resolved palette. Switching from a fixed
// theme to System can leave today's colors unchanged but must clear the override.
pub(crate) fn sync_app_theme(app: &AndroidApp, mode: theme::Appearance) {
    if let Err(error) = activity_action(app, ActivityAction::AppTheme(mode)) {
        log::warn!("Syncing Android app theme: {error}");
    }
}

pub(crate) fn activity_action(app: &AndroidApp, action: ActivityAction<'_>) -> Result<(), String> {
    gpui_mobile::android::jni::with_env(|env| {
        let raw = app.activity_as_ptr().cast();
        // NativeActivity owns this global reference for the lifetime of AndroidApp.
        let activity =
            unsafe { env.as_cast_raw::<Global<JObject>>(&raw) }.map_err(|e| e.to_string())?;
        match action {
            ActivityAction::OpenTermux => env.call_method(
                activity, jni_str!("openTermux"), jni_sig!("()V"), &[],
            ),
            ActivityAction::OpenTermuxSettings => env.call_method(
                activity, jni_str!("openTermuxSettings"), jni_sig!("()V"), &[],
            ),
            ActivityAction::CheckTermux(id) => env.call_method(
                activity, jni_str!("checkTermuxAccess"), jni_sig!("(J)V"), &[id.into()],
            ),
            ActivityAction::TermuxAccess(select) => env.call_method(
                activity, jni_str!("requestTermuxAccess"), jni_sig!("(Z)V"), &[select.into()],
            ),
            ActivityAction::OpenBatterySettings => env.call_method(
                activity,
                jni_str!("openBatterySettings"),
                jni_sig!("()V"),
                &[],
            ),
            ActivityAction::Toast(message) => {
                let text = JString::from_str(env, message).map_err(|e| e.to_string())?;
                env.call_method(
                    activity,
                    jni_str!("showToast"),
                    jni_sig!("(Ljava/lang/String;)V"),
                    &[(&text).into()],
                )
            }
            ActivityAction::HardwareText(id, key) => {
                let text = JString::from_str(env, key).map_err(|e| e.to_string())?;
                env.call_method(
                    activity,
                    jni_str!("terminalHardwareText"),
                    jni_sig!("(JLjava/lang/String;)V"),
                    &[(id as i64).into(), (&text).into()],
                )
            }
            ActivityAction::BackEnabled(enabled) => env.call_method(
                activity,
                jni_str!("setBackEnabled"),
                jni_sig!("(Z)V"),
                &[enabled.into()],
            ),
            ActivityAction::Appearance(dark_icons) => env.call_method(
                activity, jni_str!("setChromeAppearance"), jni_sig!("(Z)V"), &[dark_icons.into()],
            ),
            ActivityAction::AppTheme(mode) => env.call_method(
                activity, jni_str!("setAppTheme"), jni_sig!("(ZZ)V"),
                &[(mode == theme::Appearance::System).into(), (mode == theme::Appearance::Dark).into()],
            ),
            ActivityAction::Haptic(strength) => env.call_method(
                activity, jni_str!("keyHaptic"), jni_sig!("(I)V"), &[strength.into()],
            ),
            ActivityAction::Flush(id, token, dismiss) => env.call_method(
                activity, jni_str!("flushTerminalComposition"), jni_sig!("(JJZ)V"),
                &[(id as i64).into(), token.into(), dismiss.into()],
            ),
            ActivityAction::SelectionHandles(id, [x1, y1, x2, y2, h], connected) => env
                .call_method(
                    activity,
                    jni_str!("setSelectionHandles"),
                    jni_sig!("(JIIIIIZ)V"),
                    &[
                        (id as i64).into(),
                        x1.into(),
                        y1.into(),
                        x2.into(),
                        y2.into(),
                        h.into(),
                        connected.into(),
                    ],
                ),
            ActivityAction::StopFling(id) => env.call_method(
                activity,
                jni_str!("stopTerminalFling"),
                jni_sig!("(J)V"),
                &[(id as i64).into()],
            ),
            ActivityAction::ShowTerminalKeyboard(id) => env.call_method(
                activity,
                jni_str!("showTerminalKeyboard"),
                jni_sig!("(J)V"),
                &[(id as i64).into()],
            ),
            ActivityAction::InstallUpdate(path) => {
                let value = JString::from_str(env, path).map_err(|e| e.to_string())?;
                env.call_method(activity, jni_str!("installUpdate"),
                    jni_sig!("(Ljava/lang/String;)V"), &[(&value).into()])
            }
            ActivityAction::OpenUrl(url) => {
                let value = JString::from_str(env, url).map_err(|e| e.to_string())?;
                env.call_method(
                    activity,
                    jni_str!("openUrl"),
                    jni_sig!("(Ljava/lang/String;)V"),
                    &[(&value).into()],
                )
            }
            ActivityAction::TerminalBell => {
                env.call_method(activity, jni_str!("terminalBell"), jni_sig!("()V"), &[])
            }
            ActivityAction::TouchArea(area) => {
                let [x, y, width, height] = area.rect;
                env.call_method(
                    activity,
                    jni_str!("setTerminalTouchArea"),
                    jni_sig!("(JIIIIZ)V"),
                    &[(area.session as i64).into(), x.into(), y.into(), width.into(), height.into(), area.touchable.into()],
                )
            }
            ActivityAction::Scan => {
                env.call_method(activity, jni_str!("scanPairingCode"), jni_sig!("()V"), &[])
            }
            ActivityAction::PairingReady => env.call_method(
                activity,
                jni_str!("pairingClientReady"),
                jni_sig!("()V"),
                &[],
            ),
        }
        .map(|_| ())
        .map_err(|e| e.to_string())
    })
}
