//! Finder sends files dropped on the Dock icon through
//! `application:openFiles:`, not the URL callback GPUI installs. Add that
//! delegate method to GPUI's application delegate and queue the paths through
//! the same launch queue used by CLI and second-instance opens.

#[cfg(target_os = "macos")]
pub(crate) fn install() {
    use objc2::{
        ffi::class_addMethod, sel,
        runtime::{AnyClass, AnyObject, Imp, Sel},
    };
    use objc2_app_kit::NSApplication;
    use objc2_foundation::{NSArray, NSURL};
    use std::path::PathBuf;

    extern "C-unwind" fn open_files(
        _: &AnyObject,
        _: Sel,
        _: &NSApplication,
        files: &NSArray<NSURL>,
    ) {
        let paths = files
            .iter()
            .filter_map(|url| url.path())
            .map(|path| PathBuf::from(path.to_string()))
            .collect::<Vec<_>>();
        tracing::info!(count = paths.len(), "received Finder openFiles");
        crate::app::enqueue_macos_open_files(paths);
    }

    // The class is created by GPUI's load-time class builder and exists before
    // `NSApplication` is instantiated. Installing here (rather than via
    // `sharedApplication`) keeps the first launch on GPUI's NSApplication
    // subclass and makes the method available for cold-launch open events.
    let Some(class) = AnyClass::get(c"GPUIApplicationDelegate") else {
        return;
    };
    let selector = sel!(application:openFiles:);
    if class.instance_method(selector).is_some() {
        return;
    }
    // AppKit's `application:openFiles:` signature is exactly
    // (void, id, SEL, NSApplication *, NSArray<NSURL *> *).
    let types = c"v@:@@";
    let implementation: Imp = unsafe {
        std::mem::transmute::<
            extern "C-unwind" fn(&AnyObject, Sel, &NSApplication, &NSArray<NSURL>),
            Imp,
        >(open_files)
    };
    let added = unsafe {
        class_addMethod(
            class as *const AnyClass as *mut AnyClass,
            selector,
            implementation,
            types.as_ptr(),
        )
    };
    debug_assert!(added.as_bool(), "GPUI delegate already implements openFiles");
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn install() {}
