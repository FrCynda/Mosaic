//! The one antivirus setting Mosaic makes: Microsoft Defender leaves the index service's own exe out of real-time
//! scanning, or it reads every file the indexer reads (about 5 cores). Only while Security Center says Defender is the
//! antivirus that is on; with another one (Bitdefender, …) nothing is changed anywhere. Done here, by Windows' own
//! APIs, rather than by the installer starting PowerShell: antivirus behaviour checks flag the latter.

use std::path::Path;

use windows::core::{w, BSTR};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoSetProxyBlanket, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::Ole::{SafeArrayCreateVector, SafeArrayPutElement};
use windows::Win32::System::SecurityCenter::{IWSCProductList, WSCProductList, WSC_SECURITY_PRODUCT_STATE_ON, WSC_SECURITY_PROVIDER_ANTIVIRUS};
use windows::Win32::System::Variant::{VariantClear, VARIANT, VT_ARRAY, VT_BSTR};
use windows::Win32::System::Wmi::{IWbemLocator, WbemLocator, WBEM_FLAG_RETURN_WBEM_COMPLETE, WBEM_GENERIC_FLAG_TYPE};

/// Defender's entry in Security Center (the same on every PC).
const DEFENDER: &str = "{D68DDC3A-831F-4FAE-9E44-DA132C1ACF46}";

/// Whether Security Center lists Microsoft Defender Antivirus as on. Off when another antivirus has taken over.
pub fn active() -> bool {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Ok(list) = CoCreateInstance::<_, IWSCProductList>(&WSCProductList, None, CLSCTX_INPROC_SERVER) else { return false };
        if list.Initialize(WSC_SECURITY_PROVIDER_ANTIVIRUS).is_err() {
            return false;
        }
        (0..list.Count().unwrap_or(0) as u32).any(|i| {
            list.get_Item(i).is_ok_and(|p| {
                p.ProductGuid().is_ok_and(|g| g.to_string().eq_ignore_ascii_case(DEFENDER)) && p.ProductState().is_ok_and(|s| s == WSC_SECURITY_PRODUCT_STATE_ON)
            })
        })
    }
}

/// Add (`"Add"`) or take back (`"Remove"`) `exe` as a Defender process exclusion: what Add-MpPreference
/// -ExclusionProcess does, through the same WMI class. Needs an elevated caller.
pub fn exclusion(method: &str, exe: &Path) -> windows::core::Result<()> {
    let fail = || windows::core::Error::from(windows::Win32::Foundation::E_FAIL);
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let loc: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER)?;
        let svc = loc.ConnectServer(&BSTR::from(r"root\Microsoft\Windows\Defender"), &BSTR::new(), &BSTR::new(), &BSTR::new(), 0, &BSTR::new(), None)?;
        // 10 = RPC_C_AUTHN_WINNT, 0 = RPC_C_AUTHZ_NONE: WMI turns down the default identify-only level
        CoSetProxyBlanket(&svc, 10, 0, None, RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE, None, EOAC_NONE)?;
        let class_name = BSTR::from("MSFT_MpPreference");
        let mut class = None;
        svc.GetObject(&class_name, WBEM_FLAG_RETURN_WBEM_COMPLETE, None, Some(&mut class), None)?;
        let mut sig = None;
        class.ok_or_else(fail)?.GetMethod(&windows::core::HSTRING::from(method), 0, &mut sig, std::ptr::null_mut())?;
        let args = sig.ok_or_else(fail)?.SpawnInstance(0)?;
        // ExclusionProcess is a string[]: a one-item array
        let arr = SafeArrayCreateVector(VT_BSTR, 0, 1);
        let path = BSTR::from(exe.to_string_lossy().as_ref());
        SafeArrayPutElement(arr, &0, path.as_ptr().cast())?;
        let mut v = VARIANT::default();
        (*v.Anonymous.Anonymous).vt = VT_ARRAY | VT_BSTR;
        (*v.Anonymous.Anonymous).Anonymous.parray = arr;
        let put = args.Put(w!("ExclusionProcess"), 0, &v, 0);
        let _ = VariantClear(&mut v);
        put?;
        svc.ExecMethod(&class_name, &BSTR::from(method), WBEM_GENERIC_FLAG_TYPE(0), None, &args, None, None)
    }
}
