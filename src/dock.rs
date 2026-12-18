//! macOS Dock menu (right-click the Dock icon): the recent projects. Tauri has no API for it, so this adds AppKit's
//! `applicationDockMenu:` to the app delegate tao installs, returning a menu we keep up to date. Each item's action, also added to
//! the delegate, reports the item's tag (its index in the recent list) to the callback given to `install`.
//!
//! Everything here runs on the main thread (AppKit requires it); callers on other threads go through `run_on_main_thread`.

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use objc2::{msg_send, sel, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSApplication, NSMenu, NSMenuItem};
use objc2_foundation::NSString;
use std::cell::RefCell;
use std::sync::OnceLock;

thread_local! {
    static MENU: RefCell<Option<Retained<NSMenu>>> = const { RefCell::new(None) };
}

static ON_PICK: OnceLock<Box<dyn Fn(isize) + Send + Sync>> = OnceLock::new();

unsafe extern "C-unwind" fn dock_menu(_this: *mut AnyObject, _cmd: Sel, _sender: *mut AnyObject) -> *mut NSMenu {
    MENU.with(|m| m.borrow().as_ref().map(|menu| Retained::as_ptr(menu) as *mut NSMenu).unwrap_or(std::ptr::null_mut()))
}

unsafe extern "C-unwind" fn picked(_this: *mut AnyObject, _cmd: Sel, sender: *mut NSMenuItem) {
    if let (Some(item), Some(cb)) = (sender.as_ref(), ON_PICK.get()) {
        cb(item.tag());
    }
}

fn delegate(mtm: MainThreadMarker) -> Option<Retained<AnyObject>> {
    let app = NSApplication::sharedApplication(mtm);
    unsafe { msg_send![&*app, delegate] }
}

/// Teaches the app delegate to answer the Dock's menu request. Call once, on the main thread, after the app has started.
pub fn install(on_pick: impl Fn(isize) + Send + Sync + 'static) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let Some(delegate) = delegate(mtm) else { return };
    let _ = ON_PICK.set(Box::new(on_pick));
    let class: &AnyClass = delegate.class();
    let class = class as *const AnyClass as *mut AnyClass;
    unsafe {
        let menu_imp: Imp = std::mem::transmute(dock_menu as unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject) -> *mut NSMenu);
        objc2::ffi::class_addMethod(class, sel!(applicationDockMenu:), menu_imp, c"@@:@".as_ptr());
        let pick_imp: Imp = std::mem::transmute(picked as unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut NSMenuItem));
        objc2::ffi::class_addMethod(class, sel!(ddOpenRecentProject:), pick_imp, c"v@:@".as_ptr());
    }
}

/// Replaces the Dock menu's items with `labels` (tags 0, 1, ... in order). Main thread only.
pub fn set_items(labels: &[String]) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let Some(delegate) = delegate(mtm) else { return };
    let menu = NSMenu::new(mtm);
    for (i, label) in labels.iter().enumerate() {
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(label),
                Some(sel!(ddOpenRecentProject:)),
                &NSString::from_str(""),
            )
        };
        item.setTag(i as isize);
        unsafe { item.setTarget(Some(&*delegate)) };
        menu.addItem(&item);
    }
    MENU.with(|m| *m.borrow_mut() = if labels.is_empty() { None } else { Some(menu) });
}
