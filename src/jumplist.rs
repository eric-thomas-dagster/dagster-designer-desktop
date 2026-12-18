//! Windows taskbar jump list: a "Recent Projects" category whose entries start this program with the project's folder (a running
//! instance gets it through the single-instance plugin). Built with ICustomDestinationList; each entry is a shell link to our own
//! executable, titled with the project's name.

use crate::recent::RecentProject;
use windows::core::{Interface, HSTRING, PWSTR};
use windows::Win32::Storage::EnhancedStorage::PKEY_Title;
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::Win32::UI::Shell::Common::{IObjectArray, IObjectCollection};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::{DestinationList, EnumerableObjectCollection, ICustomDestinationList, IShellLinkW, SHStrDupW, ShellLink};

/// The argument string that passes `path` as one argument, quoted for CommandLineToArgvW: a trailing backslash would escape the
/// closing quote, so a drive root becomes `C:\.`.
pub fn quoted_arg(path: &str) -> String {
    let p = if path.ends_with('\\') { format!("{path}.") } else { path.to_string() };
    format!("\"{}\"", p.replace('"', ""))
}

/// Replaces the jump list's Recent Projects with `projects` (an empty list clears it). Runs on its own thread: COM needs an
/// apartment, and nothing here should block the caller.
pub fn update(projects: Vec<RecentProject>) {
    std::thread::spawn(move || {
        if let Err(e) = unsafe { build(&projects) } {
            eprintln!("jump list update failed: {e}");
        }
    });
}

unsafe fn build(projects: &[RecentProject]) -> windows::core::Result<()> {
    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    let exe = std::env::current_exe().map_err(|e| windows::core::Error::new(windows::core::HRESULT(-1), e.to_string()))?;
    let exe = HSTRING::from(exe.as_os_str());

    let list: ICustomDestinationList = CoCreateInstance(&DestinationList, None, CLSCTX_INPROC_SERVER)?;
    let mut slots = 0u32;
    let _removed: IObjectArray = list.BeginList(&mut slots)?;
    if !projects.is_empty() {
        let items: IObjectCollection = CoCreateInstance(&EnumerableObjectCollection, None, CLSCTX_INPROC_SERVER)?;
        for p in projects.iter().take(slots.max(1) as usize) {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            link.SetPath(&exe)?;
            link.SetArguments(&HSTRING::from(quoted_arg(&p.path)))?;
            link.SetDescription(&HSTRING::from(p.path.as_str()))?;
            link.SetIconLocation(&exe, 0)?;
            set_title(&link.cast::<IPropertyStore>()?, &p.name)?;
            items.AddObject(&link)?;
        }
        list.AppendCategory(&HSTRING::from("Recent Projects"), &items.cast::<IObjectArray>()?)?;
    }
    list.CommitList()
}

/// PKEY_Title, which a jump list entry needs (it is the text shown), as a VT_LPWSTR.
unsafe fn set_title(store: &IPropertyStore, title: &str) -> windows::core::Result<()> {
    let text: PWSTR = SHStrDupW(&HSTRING::from(title))?;
    let mut value = PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_LPWSTR,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 { pwszVal: text },
            }),
        },
    };
    let result = store.SetValue(&PKEY_Title, &value).and_then(|_| store.Commit());
    let _ = PropVariantClear(&mut value);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_one_quoted_path() {
        assert_eq!(quoted_arg(r"C:\Users\me\My Project"), r#""C:\Users\me\My Project""#);
        assert_eq!(quoted_arg(r"D:\"), r#""D:\.""#);
    }
}
