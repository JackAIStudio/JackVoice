//! macOS 程序坞右键菜单。每次弹出时读取最新的输入设备和听写状态。
//! Tauri 没有 Dock 菜单 API，通过 AppKit 的 applicationDockMenu: 返回原生菜单。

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
struct InputChoice {
    id: String,
    title: String,
    checked: bool,
    enabled: bool,
}

#[cfg(any(target_os = "macos", test))]
fn input_choices(ui: &crate::session::UiState) -> Vec<InputChoice> {
    let enabled = !ui.is_live_dictation() && !ui.mic_testing;
    let selected = &ui.selected_input_device_id;
    let mut choices = vec![InputChoice {
        id: String::new(),
        title: "自动（跟随系统）".into(),
        checked: selected.is_empty(),
        enabled,
    }];
    if !selected.is_empty() && !ui.input_devices.iter().any(|d| &d.id == selected) {
        choices.push(InputChoice {
            id: selected.clone(),
            title: format!("{}（未连接）", ui.selected_input_device_name),
            checked: true,
            enabled: false,
        });
    }
    for device in &ui.input_devices {
        choices.push(InputChoice {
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

#[cfg(target_os = "macos")]
mod imp {
    use super::{input_choices, MENU_ITEM_TITLE};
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
                        let _ = app.emit("jackvoice://mic-error", error);
                    }
                }
            }
        }
    );

    type ApplicationDockMenuFn =
        unsafe extern "C-unwind" fn(&AnyObject, Sel, &NSApplication) -> *mut NSMenu;

    fn menu_state(app: &AppHandle) -> Option<UiState> {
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
        Some(
            rx.recv_timeout(Duration::from_millis(budget_ms))
                .ok()
                .and_then(Result::ok)
                .unwrap_or(cached),
        )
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
        ui: Option<&UiState>,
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
        if let Some(ui) = ui {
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
        }
        menu.addItem(&item(MENU_ITEM_TITLE, Some(sel!(recenterCapsule:))));
        menu
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
