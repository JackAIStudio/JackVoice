//! macOS 程序坞右键菜单。每次弹出时读取最新的输入设备、识别偏好和听写状态。
//! Tauri 没有 Dock 菜单 API，通过 AppKit 的 applicationDockMenu: 返回原生菜单。

#[cfg(any(target_os = "macos", test))]
use crate::local_asr::{AutoPreference, Mode, ModelStatus};
use tauri::AppHandle;

#[cfg(any(target_os = "macos", test))]
pub const MENU_ITEM_TITLE: &str = "将预览胶囊移到屏幕中央";

pub fn setup(_app: &AppHandle) {
    #[cfg(target_os = "macos")]
    {
        let _ = imp::APP.set(_app.clone());
        imp::install();
    }
}

#[cfg(any(target_os = "macos", test))]
struct MenuChoice<T> {
    id: T,
    title: String,
    checked: bool,
    enabled: bool,
}

#[cfg(any(target_os = "macos", test))]
fn input_choices(ui: &crate::session::UiState) -> Vec<MenuChoice<String>> {
    let enabled = !ui.is_live_dictation() && !ui.mic_testing;
    let selected = &ui.selected_input_device_id;
    let mut choices = vec![MenuChoice {
        id: String::new(),
        title: "自动（跟随系统）".into(),
        checked: selected.is_empty(),
        enabled,
    }];
    if !selected.is_empty() && !ui.input_devices.iter().any(|d| &d.id == selected) {
        choices.push(MenuChoice {
            id: selected.clone(),
            title: format!("{}（未连接）", ui.selected_input_device_name),
            checked: true,
            enabled: false,
        });
    }
    for device in &ui.input_devices {
        choices.push(MenuChoice {
            id: device.id.clone(),
            title: if device.is_default {
                format!("{}（系统默认）", device.name)
            } else {
                device.name.clone()
            },
            checked: &device.id == selected,
            enabled,
        });
    }
    choices
}

// 用非零的 NSMenuItem tag 传递所选模式，避免依赖菜单顺序或本地化文案。
#[cfg(any(target_os = "macos", test))]
const MODES: [(isize, Mode, &str); 3] = [
    (1, Mode::Auto, "自动"),
    (2, Mode::Local, "仅本地"),
    (3, Mode::Cloud, "仅云端"),
];

#[cfg(any(target_os = "macos", test))]
fn mode_for_tag(tag: isize) -> Option<Mode> {
    MODES
        .into_iter()
        .find(|item| item.0 == tag)
        .map(|item| item.1)
}

#[cfg(any(target_os = "macos", test))]
fn recognition_choices(
    ui: &crate::session::UiState,
    model: &ModelStatus,
    can_switch: bool,
) -> Vec<MenuChoice<isize>> {
    // 与设置页保持一致。即使离线引擎不可用，也要允许退出之前保存的仅本地模式。
    if !model.supported && ui.recognition_mode != Mode::Local {
        return Vec::new();
    }
    let enabled = can_switch && matches!(ui.phase.as_str(), "idle" | "error");
    MODES
        .into_iter()
        .map(|(id, mode, title)| MenuChoice {
            id,
            title: if mode == Mode::Auto && model.supported {
                let preference = match ui.auto_preference {
                    AutoPreference::Local => "本地优先",
                    AutoPreference::Cloud => "云端优先",
                };
                format!("{title}（{preference}）")
            } else {
                title.into()
            },
            checked: mode == ui.recognition_mode,
            enabled: enabled && (mode != Mode::Local || model.installed),
        })
        .collect()
}

#[cfg(target_os = "macos")]
mod imp {
    use super::{input_choices, mode_for_tag, recognition_choices, MenuChoice, MENU_ITEM_TITLE};
    use crate::session::{AppState, UiState};
    use objc2::ffi::class_addMethod;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
    use objc2::{define_class, msg_send, sel, MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{NSApplication, NSControlStateValueOn, NSMenu, NSMenuItem};
    use objc2_foundation::{NSObject, NSString};
    use std::cell::OnceCell;
    use std::mem::transmute;
    use std::sync::{mpsc, Once, OnceLock};
    use std::time::Duration;
    use tauri::{AppHandle, Emitter, Manager};

    pub(super) static APP: OnceLock<AppHandle> = OnceLock::new();
    static INSTALL: Once = Once::new();

    // NSMenuItem 对 target 是弱引用。只有这个对象需要跨菜单保留。
    thread_local! {
        static TARGET: OnceCell<Retained<DockMenuTarget>> = const { OnceCell::new() };
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[name = "JackVoiceDockMenuTarget"]
        #[thread_kind = MainThreadOnly]
        struct DockMenuTarget;

        impl DockMenuTarget {
            #[unsafe(method(recenterCapsule:))]
            fn recenter_capsule(&self, _sender: Option<&AnyObject>) {
                let Some(app) = APP.get() else { return };
                crate::dock_reopen::cancel_pending();
                if let Err(error) = crate::overlay::recenter_and_flash_overlay(app.clone()) {
                    eprintln!("[dock-menu] 将预览胶囊移到屏幕中央失败：{error}");
                }
            }

            #[unsafe(method(chooseInput:))]
            fn choose_input(&self, sender: &NSMenuItem) {
                let Some(app) = APP.get() else { return };
                let Some(value) = sender.representedObject() else { return };
                let Some(id) = value.downcast_ref::<NSString>() else { return };
                crate::dock_reopen::cancel_pending();
                match app.state::<AppState>().set_input_device(id.to_string()) {
                    Ok(ui) => { let _ = app.emit("jackvoice://state", ui); }
                    Err(error) => {
                        eprintln!("[dock-menu] 切换麦克风失败：{error}");
                        let _ = app.emit("jackvoice://dock-error", error);
                    }
                }
            }

            #[unsafe(method(chooseRecognitionMode:))]
            fn choose_recognition_mode(&self, sender: &NSMenuItem) {
                let Some(app) = APP.get() else { return };
                let Some(mode) = mode_for_tag(sender.tag()) else { return };
                crate::dock_reopen::cancel_pending();
                let state = app.state::<AppState>();
                if state.snapshot().recognition_mode == mode {
                    return;
                }
                // 与设置页共用同一条命令，点击时再次检查录音和重转状态。
                if let Err(error) = crate::set_recognition_mode(mode, None, state, app.clone()) {
                    eprintln!("[dock-menu] 切换识别方式失败：{error}");
                    let _ = app.emit("jackvoice://dock-error", error);
                }
            }
        }
    );

    type ApplicationDockMenuFn =
        unsafe extern "C-unwind" fn(&AnyObject, Sel, &NSApplication) -> *mut NSMenu;

    struct MenuState {
        ui: UiState,
        modes: Vec<MenuChoice<isize>>,
    }

    fn menu_state(app: &AppHandle) -> Option<MenuState> {
        let state = app.try_state::<AppState>()?;
        let cached = state.snapshot();
        // 首次设置前不访问音频设备。HAL 若正阻塞，及时使用最近的快照。
        if !cached.onboarding_completed
            || !crate::onboarding::microphone_authorization().is_authorized()
        {
            return None;
        }
        // 第一次调用 HAL 需要额外的初始化时间；已有列表时优先让菜单快速弹出。
        let budget_ms = if cached.input_devices.is_empty() {
            250
        } else {
            80
        };
        let (tx, rx) = mpsc::channel();
        let app = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let _ = tx.send(app.state::<AppState>().refresh_input_devices());
        });
        let ui = rx
            .recv_timeout(Duration::from_millis(budget_ms))
            .ok()
            .and_then(Result::ok)
            .unwrap_or(cached);
        let modes = recognition_choices(
            &ui,
            &state.local_engine.status(),
            state.can_switch_recognition_mode(),
        );
        Some(MenuState { ui, modes })
    }

    unsafe extern "C-unwind" fn application_dock_menu(
        _this: &AnyObject,
        _cmd: Sel,
        _sender: &NSApplication,
    ) -> *mut NSMenu {
        let Some(mtm) = MainThreadMarker::new() else {
            return std::ptr::null_mut();
        };
        let state = APP.get().and_then(menu_state);
        let menu = TARGET.with(|cell| {
            let target = cell.get_or_init(|| unsafe {
                msg_send![super(mtm.alloc::<DockMenuTarget>().set_ivars(())), init]
            });
            build_menu(mtm, target, state.as_ref())
        });
        Retained::autorelease_return(menu)
    }

    pub fn install() {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        INSTALL.call_once(|| {
            let ns_app = NSApplication::sharedApplication(mtm);
            if unsafe { inject_delegate_method(&ns_app) } {
                eprintln!("[dock-menu] 程序坞右键菜单已安装");
            }
        });
    }

    /// 把 `applicationDockMenu:` 注入 NSApp 当前的 delegate 类。返回是否可以继续装菜单。
    unsafe fn inject_delegate_method(ns_app: &NSApplication) -> bool {
        let delegate: Option<Retained<AnyObject>> = unsafe { msg_send![ns_app, delegate] };
        let Some(delegate) = delegate else {
            eprintln!("[dock-menu] NSApplication 还没有 delegate，跳过程序坞菜单");
            return false;
        };

        let class = delegate.class() as *const AnyClass as *mut AnyClass;
        let imp: Imp = unsafe { transmute(application_dock_menu as ApplicationDockMenuFn) };
        let added =
            unsafe { class_addMethod(class, sel!(applicationDockMenu:), imp, c"@@:@".as_ptr()) }
                .as_bool();

        if !added {
            eprintln!("[dock-menu] NSApplication delegate 已有 applicationDockMenu:，不覆盖");
            return false;
        }

        // delegate 是在注入之前设置的，重新设置一次让 AppKit 重新读取它的方法表。
        let _: () = unsafe { msg_send![ns_app, setDelegate: &*delegate] };
        true
    }

    fn build_menu(
        mtm: MainThreadMarker,
        target: &DockMenuTarget,
        state: Option<&MenuState>,
    ) -> Retained<NSMenu> {
        let item = |title: &str, action| unsafe {
            let item = NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str(title),
                action,
                &NSString::from_str(""),
            );
            item.setTarget(Some(target));
            item
        };
        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);
        if let Some(MenuState { ui, modes }) = state {
            let title = if ui.is_live_dictation() || ui.mic_testing {
                if !ui.active_input_device_name.is_empty() {
                    format!("麦克风 · {}", ui.active_input_device_name)
                } else {
                    "麦克风".into()
                }
            } else if ui.selected_input_device_id.is_empty() {
                "麦克风 · 自动".into()
            } else {
                format!("麦克风 · {}", ui.selected_input_device_name)
            };
            let root = item(&title, None);
            let inputs = NSMenu::new(mtm);
            inputs.setAutoenablesItems(false);
            for choice in input_choices(ui) {
                if !choice.id.is_empty() && inputs.numberOfItems() == 1 {
                    inputs.addItem(&NSMenuItem::separatorItem(mtm));
                }
                let option = item(&choice.title, Some(sel!(chooseInput:)));
                // 稳定 ID 随菜单项一起复制，热插拔后不按数组下标或显示名猜设备。
                unsafe { option.setRepresentedObject(Some(&NSString::from_str(&choice.id))) };
                option.setEnabled(choice.enabled);
                if choice.checked {
                    option.setState(NSControlStateValueOn);
                }
                inputs.addItem(&option);
            }
            root.setSubmenu(Some(&inputs));
            menu.addItem(&root);

            if let Some(current) = modes.iter().find(|choice| choice.checked) {
                let root = item(&format!("识别方式 · {}", current.title), None);
                let submenu = NSMenu::new(mtm);
                submenu.setAutoenablesItems(false);
                for choice in modes {
                    let option = item(&choice.title, Some(sel!(chooseRecognitionMode:)));
                    option.setTag(choice.id);
                    option.setEnabled(choice.enabled);
                    if choice.checked {
                        option.setState(NSControlStateValueOn);
                    }
                    submenu.addItem(&option);
                }
                root.setSubmenu(Some(&submenu));
                menu.addItem(&root);
            }
        }
        menu.addItem(&item(MENU_ITEM_TITLE, Some(sel!(recenterCapsule:))));
        menu
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model_status() -> ModelStatus {
        ModelStatus {
            supported: true,
            installed: true,
            downloading: false,
            bytes: 0,
            total: 0,
        }
    }

    #[test]
    fn mode_tags_and_checkmarks_follow_preference_even_during_failover() {
        let mut ui = crate::session::UiState::default();
        let model = model_status();
        assert_eq!(ui.recognition_mode, Mode::Auto);
        ui.recognition_phase = "local".into();
        for selected in [Mode::Auto, Mode::Local, Mode::Cloud] {
            ui.recognition_mode = selected;
            let choices = recognition_choices(&ui, &model, true);
            assert_eq!(choices.len(), 3);
            for (option, (mode, label)) in choices.iter().zip([
                (Mode::Auto, "自动（本地优先）"),
                (Mode::Local, "仅本地"),
                (Mode::Cloud, "仅云端"),
            ]) {
                assert_eq!(mode_for_tag(option.id), Some(mode));
                assert_eq!(option.title, label);
                assert_eq!(option.checked, mode == selected);
                assert!(option.enabled);
            }
        }
        assert_eq!(mode_for_tag(0), None);
        assert_eq!(mode_for_tag(-1), None);
        ui.auto_preference = AutoPreference::Cloud;
        assert_eq!(
            recognition_choices(&ui, &model, true)[0].title,
            "自动（云端优先）"
        );
    }

    #[test]
    fn mode_options_lock_until_dictation_and_retries_are_finished() {
        let mut ui = crate::session::UiState::default();
        let model = model_status();
        for phase in ["starting", "connecting", "recording", "finalizing"] {
            ui.phase = phase.into();
            let choices = recognition_choices(&ui, &model, true);
            assert!(choices[0].checked);
            assert!(choices.iter().all(|option| !option.enabled));
        }
        for phase in ["idle", "error"] {
            ui.phase = phase.into();
            assert!(recognition_choices(&ui, &model, false)
                .iter()
                .all(|option| !option.enabled));
            assert!(recognition_choices(&ui, &model, true)
                .iter()
                .all(|option| option.enabled));
        }
    }

    #[test]
    fn missing_model_disables_only_local_and_never_traps_a_local_user() {
        let mut ui = crate::session::UiState::default();
        let mut model = model_status();
        model.installed = false;
        let choices = recognition_choices(&ui, &model, true);
        assert!(choices[0].enabled && !choices[1].enabled && choices[2].enabled);
        model.supported = false;
        assert!(recognition_choices(&ui, &model, true).is_empty());
        ui.recognition_mode = Mode::Local;
        let choices = recognition_choices(&ui, &model, true);
        assert!(choices[1].checked && !choices[1].enabled);
        assert!(choices[0].enabled && choices[2].enabled);
    }

    #[test]
    fn automatic_and_explicit_input_are_distinct_even_for_the_default_device() {
        let mut ui = crate::session::UiState::default();
        ui.input_devices.push(crate::audio::InputDeviceInfo {
            id: "coreaudio:macbook".into(),
            name: "MacBook Pro麦克风".into(),
            is_default: true,
            is_virtual: false,
        });
        let choices = input_choices(&ui);
        assert!(choices[0].id.is_empty() && choices[0].checked && choices[0].enabled);
        assert!(!choices[1].checked && choices[1].title.contains("系统默认"));
        ui.selected_input_device_id = "coreaudio:macbook".into();
        let choices = input_choices(&ui);
        assert!(!choices[0].checked && choices[1].checked);
        assert_eq!(choices[1].id, ui.selected_input_device_id);
    }

    #[test]
    fn offline_preference_stays_checked_and_live_input_is_locked() {
        let mut ui = crate::session::UiState::default();
        ui.selected_input_device_id = "coreaudio:dji".into();
        ui.selected_input_device_name = "DJI MIC MINI".into();
        let choices = input_choices(&ui);
        assert!(choices[0].enabled && !choices[0].checked);
        assert!(choices[1].checked && !choices[1].enabled);
        assert_eq!(choices[1].title, "DJI MIC MINI（未连接）");
        for phase in ["starting", "recording", "connecting"] {
            ui.phase = phase.into();
            assert!(input_choices(&ui).iter().all(|item| !item.enabled));
        }
        ui.phase = "finalizing".into();
        assert!(input_choices(&ui)[0].enabled);
        ui.mic_testing = true;
        assert!(!input_choices(&ui)[0].enabled);
    }

    #[test]
    fn menu_item_title_matches_settings_wording() {
        assert_eq!(MENU_ITEM_TITLE, "将预览胶囊移到屏幕中央");
    }

    /// 非主线程调用不能崩：macOS 上安静跳过（cargo test 的测试线程不是主线程）。
    #[cfg(target_os = "macos")]
    #[test]
    fn install_off_the_main_thread_is_a_no_op() {
        assert!(
            objc2::MainThreadMarker::new().is_none(),
            "测试线程不应被当成主线程"
        );
        imp::install();
        imp::install();
    }
}
