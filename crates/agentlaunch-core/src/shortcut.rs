use std::path::{Path, PathBuf};

use directories::{ProjectDirs, UserDirs};

use crate::config::AgentConfig;
use crate::discovery::DiscoveryEngine;
use crate::error::{CoreError, Result};

/// Result of creating a desktop shortcut for an agent.
#[derive(Debug, Clone)]
pub struct ShortcutResult {
    pub shortcut_path: PathBuf,
    pub target_launcher: PathBuf,
    pub icon_source: Option<PathBuf>,
}

/// Returns the stable directory where extracted `.ico` files are cached so shortcuts
/// survive MSIX/Appx and Squirrel versioned-path updates.
pub fn icon_cache_dir() -> Result<PathBuf> {
    let proj = ProjectDirs::from("dev", "AgentLaunch", "AgentLaunch")
        .ok_or_else(|| CoreError::Config("cannot determine OS data directory".into()))?;
    Ok(proj.data_local_dir().join("icons"))
}

/// Returns the stable cached `.ico` path for `agent_id`.
pub fn cached_icon_path(agent_id: &str) -> Result<PathBuf> {
    let safe_id: String = agent_id
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            _ => c,
        })
        .collect();
    Ok(icon_cache_dir()?.join(format!("{safe_id}.ico")))
}

/// Extracts the primary icon from `exe_path` into a stable `.ico` file for `agent_id`.
/// Returns `Ok(Some(path))` on Windows when extraction succeeds, or `Ok(None)` on non-Windows.
pub fn cache_agent_icon(agent_id: &str, exe_path: &Path) -> Result<Option<PathBuf>> {
    #[cfg(windows)]
    {
        let ico_bytes = extract_exe_icon_to_ico(exe_path)?;
        let ico_path = cached_icon_path(agent_id)?;
        if let Some(parent) = ico_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let changed = std::fs::read(&ico_path).ok().as_deref() != Some(ico_bytes.as_slice());
        if changed {
            std::fs::write(&ico_path, &ico_bytes)?;
            notify_shell_icon_changed();
        }
        Ok(Some(ico_path))
    }
    #[cfg(not(windows))]
    {
        let _ = (agent_id, exe_path);
        Ok(None)
    }
}

/// Best-effort refresh of an already-cached icon when launching an agent,
/// so if the app updates its brand icon, shortcuts automatically pick it up.
pub fn refresh_cached_icon_if_present(agent_id: &str, exe_path: &Path) {
    #[cfg(windows)]
    {
        if let Ok(ico_path) = cached_icon_path(agent_id)
            && ico_path.exists()
        {
            let _ = cache_agent_icon(agent_id, exe_path);
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (agent_id, exe_path);
    }
}

/// Creates a desktop shortcut that invokes `launcher_exe --launch <agent.id> --force-restart`
/// while preserving the agent's original executable icon via a stable local `.ico` cache.
pub fn create_desktop_shortcut(
    agent: &AgentConfig,
    launcher_exe: &Path,
) -> Result<ShortcutResult> {
    let user_dirs = UserDirs::new()
        .ok_or_else(|| CoreError::Config("cannot determine user directories".into()))?;
    let desktop = user_dirs
        .desktop_dir()
        .ok_or_else(|| CoreError::Config("cannot determine Desktop directory".into()))?;

    let resolved = DiscoveryEngine::resolve_config(agent);
    let icon_source = resolved.executable;

    #[cfg(windows)]
    {
        let stable_icon = icon_source
            .as_deref()
            .and_then(|exe| cache_agent_icon(&agent.id, exe).ok().flatten())
            .or(icon_source);
        create_windows_lnk(desktop, agent, launcher_exe, stable_icon.as_deref())
    }
    #[cfg(target_os = "macos")]
    {
        create_macos_app_shortcut(desktop, agent, launcher_exe, icon_source.as_deref())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (desktop, agent, launcher_exe, icon_source);
        Err(CoreError::Config(
            "desktop shortcut creation is currently supported on Windows and macOS".into(),
        ))
    }
}

/// Native Win32 COM (`IShellLinkW` + `IPersistFile`) shortcut creation — completes in < 1ms
/// without spawning PowerShell.
#[cfg(windows)]
fn create_windows_lnk(
    desktop: &Path,
    agent: &AgentConfig,
    launcher_exe: &Path,
    icon_source: Option<&Path>,
) -> Result<ShortcutResult> {
    use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize, IPersistFile,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    use windows::core::{HSTRING, Interface};

    let safe_name: String = agent
        .name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            _ => c,
        })
        .collect();
    let lnk_path = desktop.join(format!("{safe_name} (Proxy).lnk"));

    let target_h = HSTRING::from(launcher_exe.as_os_str());
    let args_h = HSTRING::from(format!("--launch {} --force-restart", agent.id));
    let desc_h = HSTRING::from(format!("Launch {} via AgentLaunch proxy", agent.name));
    let icon_h = HSTRING::from(icon_source.unwrap_or(launcher_exe).as_os_str());
    let lnk_h = HSTRING::from(lnk_path.as_os_str());

    unsafe {
        let init_hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let should_uninit = init_hr == S_OK || init_hr == S_FALSE;
        if init_hr.is_err() && init_hr != RPC_E_CHANGED_MODE {
            return Err(CoreError::Config(format!(
                "CoInitializeEx failed: {init_hr:?}"
            )));
        }

        let res: Result<()> = (|| {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| CoreError::Config(format!("CoCreateInstance(ShellLink) failed: {e}")))?;

            link.SetPath(&target_h)
                .map_err(|e| CoreError::Config(format!("IShellLinkW::SetPath failed: {e}")))?;
            link.SetArguments(&args_h)
                .map_err(|e| CoreError::Config(format!("IShellLinkW::SetArguments failed: {e}")))?;
            link.SetDescription(&desc_h)
                .map_err(|e| CoreError::Config(format!("IShellLinkW::SetDescription failed: {e}")))?;
            link.SetIconLocation(&icon_h, 0)
                .map_err(|e| CoreError::Config(format!("IShellLinkW::SetIconLocation failed: {e}")))?;

            let persist: IPersistFile = link
                .cast()
                .map_err(|e| CoreError::Config(format!("cast to IPersistFile failed: {e}")))?;
            persist
                .Save(&lnk_h, true)
                .map_err(|e| CoreError::Config(format!("IPersistFile::Save failed: {e}")))?;
            Ok(())
        })();

        if should_uninit {
            CoUninitialize();
        }
        res?;
    }

    Ok(ShortcutResult {
        shortcut_path: lnk_path,
        target_launcher: launcher_exe.to_path_buf(),
        icon_source: icon_source.map(Path::to_path_buf),
    })
}

#[cfg(windows)]
fn notify_shell_icon_changed() {
    use windows::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
    }
}

/// Losslessly extracts the primary `RT_GROUP_ICON` (index 0) and all its `RT_ICON` images
/// from a Windows PE executable (`.exe` / `.dll`) into a standalone `.ico` byte buffer.
#[cfg(windows)]
fn extract_exe_icon_to_ico(exe_path: &Path) -> Result<Vec<u8>> {
    use windows::Win32::Foundation::{BOOL, FreeLibrary, HANDLE, HMODULE};
    use windows::Win32::System::LibraryLoader::{
        EnumResourceNamesW, FindResourceW, LOAD_LIBRARY_AS_DATAFILE,
        LOAD_LIBRARY_AS_IMAGE_RESOURCE, LoadLibraryExW, LoadResource, LockResource, SizeofResource,
    };
    use windows::core::{HSTRING, PCWSTR};

    const RT_ICON: PCWSTR = PCWSTR(3 as *const u16);
    const RT_GROUP_ICON: PCWSTR = PCWSTR(14 as *const u16);

    enum ResName {
        Int(u16),
        Wide(Vec<u16>),
    }

    struct ModuleGuard(HMODULE);
    impl Drop for ModuleGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = FreeLibrary(self.0);
            }
        }
    }

    unsafe extern "system" fn enum_first_group_icon(
        _hmodule: HMODULE,
        _lptype: PCWSTR,
        lpname: PCWSTR,
        lparam: isize,
    ) -> BOOL {
        let out = unsafe { &mut *(lparam as *mut Option<ResName>) };
        let raw = lpname.0 as usize;
        if raw < 0x10000 {
            *out = Some(ResName::Int(raw as u16));
        } else {
            let mut len = 0usize;
            while unsafe { *lpname.0.add(len) } != 0 {
                len += 1;
            }
            let slice = unsafe { std::slice::from_raw_parts(lpname.0, len + 1) };
            *out = Some(ResName::Wide(slice.to_vec()));
        }
        BOOL(0) // Stop after the first group icon (index 0)
    }

    unsafe fn load_resource_bytes(hmodule: HMODULE, name: PCWSTR, res_type: PCWSTR) -> Option<Vec<u8>> {
        let hrsrc = unsafe { FindResourceW(hmodule, name, res_type) };
        if hrsrc.is_invalid() {
            return None;
        }
        let size = unsafe { SizeofResource(hmodule, hrsrc) } as usize;
        if size == 0 {
            return None;
        }
        let hglobal = unsafe { LoadResource(hmodule, hrsrc) }.ok()?;
        let ptr = unsafe { LockResource(hglobal) };
        if ptr.is_null() {
            return None;
        }
        let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, size) };
        Some(bytes.to_vec())
    }

    let path_h = HSTRING::from(exe_path.as_os_str());
    let hmodule = unsafe {
        LoadLibraryExW(
            &path_h,
            HANDLE::default(),
            LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE,
        )
    }
    .map_err(|e| CoreError::Config(format!("LoadLibraryExW({}) failed: {e}", exe_path.display())))?;
    let _guard = ModuleGuard(hmodule);

    let mut first_group: Option<ResName> = None;
    unsafe {
        let _ = EnumResourceNamesW(
            hmodule,
            RT_GROUP_ICON,
            Some(enum_first_group_icon),
            (&mut first_group as *mut Option<ResName>) as isize,
        );
    }

    let group_name = first_group.ok_or_else(|| {
        CoreError::Config(format!("no RT_GROUP_ICON resource found in {}", exe_path.display()))
    })?;

    let group_bytes = unsafe {
        match &group_name {
            ResName::Int(id) => load_resource_bytes(hmodule, PCWSTR(*id as usize as *const u16), RT_GROUP_ICON),
            ResName::Wide(buf) => load_resource_bytes(hmodule, PCWSTR(buf.as_ptr()), RT_GROUP_ICON),
        }
    }
    .ok_or_else(|| {
        CoreError::Config(format!("failed to load RT_GROUP_ICON from {}", exe_path.display()))
    })?;

    build_ico_from_group(&group_bytes, |icon_id| unsafe {
        load_resource_bytes(hmodule, PCWSTR(icon_id as usize as *const u16), RT_ICON)
    })
}

/// Converts raw Win32 `RT_GROUP_ICON` bytes + a loader for `RT_ICON` entries into a valid `.ico` file.
#[cfg(any(windows, test))]
fn build_ico_from_group<F>(group_bytes: &[u8], mut load_icon: F) -> Result<Vec<u8>>
where
    F: FnMut(u16) -> Option<Vec<u8>>,
{
    if group_bytes.len() < 6 {
        return Err(CoreError::Config("RT_GROUP_ICON header truncated".into()));
    }
    let res_type = u16::from_le_bytes([group_bytes[2], group_bytes[3]]);
    let count = u16::from_le_bytes([group_bytes[4], group_bytes[5]]) as usize;
    if res_type != 1 || count == 0 {
        return Err(CoreError::Config("invalid RT_GROUP_ICON header".into()));
    }

    const GRP_ENTRY_SIZE: usize = 14;
    const ICO_ENTRY_SIZE: usize = 16;

    let mut entries: Vec<([u8; 8], Vec<u8>)> = Vec::with_capacity(count);
    for i in 0..count {
        let offset = 6 + i * GRP_ENTRY_SIZE;
        if offset + GRP_ENTRY_SIZE > group_bytes.len() {
            break;
        }
        let header8: [u8; 8] = group_bytes[offset..offset + 8].try_into().unwrap();
        let icon_id = u16::from_le_bytes([group_bytes[offset + 12], group_bytes[offset + 13]]);
        if let Some(data) = load_icon(icon_id)
            && !data.is_empty()
        {
            entries.push((header8, data));
        }
    }

    if entries.is_empty() {
        return Err(CoreError::Config("no valid RT_ICON images in group".into()));
    }

    let entry_count = entries.len() as u16;
    let total_data_len: usize = entries.iter().map(|(_, d)| d.len()).sum();
    let header_and_dir_len = 6 + entries.len() * ICO_ENTRY_SIZE;

    let mut out = Vec::with_capacity(header_and_dir_len + total_data_len);
    out.extend_from_slice(&0u16.to_le_bytes()); // idReserved
    out.extend_from_slice(&1u16.to_le_bytes()); // idType = ICO
    out.extend_from_slice(&entry_count.to_le_bytes());

    let mut image_offset = header_and_dir_len as u32;
    for (header8, data) in &entries {
        out.extend_from_slice(header8);
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&image_offset.to_le_bytes());
        image_offset += data.len() as u32;
    }

    for (_, data) in entries {
        out.extend_from_slice(&data);
    }

    Ok(out)
}

#[cfg(target_os = "macos")]
fn create_macos_app_shortcut(
    desktop: &Path,
    agent: &AgentConfig,
    launcher_exe: &Path,
    icon_source: Option<&Path>,
) -> Result<ShortcutResult> {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let app_dir = desktop.join(format!("{} (Proxy).app", agent.name));
    let contents = app_dir.join("Contents");
    let macos_dir = contents.join("MacOS");
    fs::create_dir_all(&macos_dir)?;

    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleExecutable</key>
    <string>launch</string>
    <key>CFBundleName</key>
    <string>{name} (Proxy)</string>
    <key>CFBundleIdentifier</key>
    <string>dev.agentlaunch.shortcut.{id}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
</dict>
</plist>
"#,
        name = agent.name,
        id = agent.id
    );
    fs::write(contents.join("Info.plist"), plist)?;

    let script = format!(
        "#!/bin/sh\nexec \"{}\" --launch \"{}\" --force-restart\n",
        launcher_exe.display(),
        agent.id
    );
    let exec_path = macos_dir.join("launch");
    fs::write(&exec_path, script)?;
    let mut perms = fs::metadata(&exec_path)?.permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&exec_path, perms)?;

    Ok(ShortcutResult {
        shortcut_path: app_dir,
        target_launcher: launcher_exe.to_path_buf(),
        icon_source: icon_source.map(Path::to_path_buf),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_ico_from_pe_group() {
        // 1 entry in RT_GROUP_ICON: 32x32, 32-bit, icon id = 7
        let mut group = Vec::new();
        group.extend_from_slice(&0u16.to_le_bytes()); // reserved
        group.extend_from_slice(&1u16.to_le_bytes()); // type = icon
        group.extend_from_slice(&1u16.to_le_bytes()); // count = 1
        group.extend_from_slice(&[32, 32, 0, 0]); // w, h, colorCount, reserved
        group.extend_from_slice(&1u16.to_le_bytes()); // planes
        group.extend_from_slice(&32u16.to_le_bytes()); // bitCount
        group.extend_from_slice(&4u32.to_le_bytes()); // bytesInRes
        group.extend_from_slice(&7u16.to_le_bytes()); // nId

        let fake_png = vec![0x89, b'P', b'N', b'G'];
        let ico = build_ico_from_group(&group, |id| (id == 7).then(|| fake_png.clone()))
            .expect("should build ico");

        // Header (6) + 1 ICONDIRENTRY (16) + payload (4) = 26 bytes
        assert_eq!(ico.len(), 26);
        assert_eq!(&ico[0..6], &[0, 0, 1, 0, 1, 0]);
        assert_eq!(&ico[6..14], &[32, 32, 0, 0, 1, 0, 32, 0]);
        assert_eq!(u32::from_le_bytes(ico[14..18].try_into().unwrap()), 4);
        assert_eq!(u32::from_le_bytes(ico[18..22].try_into().unwrap()), 22);
        assert_eq!(&ico[22..26], fake_png.as_slice());
    }
}
