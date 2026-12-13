//! 安装包校验：Authenticode 签名（WinVerifyTrust）+ SHA256 + 状态哈希 pin。
//!
//! 安全原则「先校验再安装」：签名校验或哈希 pin 任一不通过即视为不可信，
//! 绝不进入安装流程。

use std::io::Read;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use sha2::{Digest, Sha256};
use windows::Win32::Foundation::{HANDLE, HWND};
use windows::Win32::Security::Cryptography::{
    CERT_CONTEXT, CERT_FIND_SUBJECT_CERT, CERT_INFO, CERT_NAME_SIMPLE_DISPLAY_TYPE,
    CERT_QUERY_CONTENT_FLAG_ALL, CERT_QUERY_ENCODING_TYPE, CERT_QUERY_FORMAT_FLAG_ALL,
    CERT_QUERY_OBJECT_FILE, CMSG_SIGNER_INFO, CMSG_SIGNER_INFO_PARAM, CertCloseStore,
    CertFindCertificateInStore, CertFreeCertificateContext, CertGetNameStringW, CryptMsgClose,
    CryptMsgGetParam, CryptQueryObject, HCERTSTORE, PKCS_7_ASN_ENCODING, X509_ASN_ENCODING,
};
use windows::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0,
    WINTRUST_DATA_PROVIDER_FLAGS, WINTRUST_DATA_STATE_ACTION, WINTRUST_DATA_UICONTEXT,
    WINTRUST_FILE_INFO, WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_UI_NONE, WinVerifyTrust,
};
use windows::core::{PCWSTR, PWSTR};

use crate::state::State;
use crate::{Error, Result};

/// 校验结果。
#[derive(Debug, Clone, serde::Serialize)]
pub struct Verification {
    pub sha256: String,
    pub signer: String,
    pub size_bytes: u64,
}

/// Authenticode 校验的中间结果。
struct AuthenticodeInfo {
    trusted: bool,
    signer: String,
    detail: String,
}

/// 完整校验入口：SHA256 → Authenticode → 签名者必须为微软 → 状态 pin 对比。
pub fn verify_msu(path: &Path, kb: u32, state: &State) -> Result<Verification> {
    let meta = std::fs::metadata(path)?;
    let sha256 = sha256_file(path)?;
    let info = authenticode_verify(path)?;
    if !info.trusted {
        return Err(Error::Verify(format!(
            "Authenticode 校验未通过（{}）",
            info.detail
        )));
    }
    if !info.signer.contains("Microsoft") {
        return Err(Error::Verify(format!(
            "签名者不是微软，拒绝安装: {}",
            info.signer
        )));
    }
    if let Some(pin) = state.verified_hash(kb)
        && pin.sha256 != sha256
    {
        return Err(Error::Verify(format!(
            "KB{kb} 的 SHA256 与先前已验证记录不一致：本次 {sha256}，记录 {}。同一 KB 的哈希不应变化，请人工核对 Catalog 页面。",
            pin.sha256
        )));
    }
    Ok(Verification {
        sha256,
        signer: info.signer,
        size_bytes: meta.len(),
    })
}

/// 流式计算 SHA256（安装包可达 GB 级，不能整块读入内存）。
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// `WinVerifyTrust` + 签名者名称提取（任一步失败都视为不可信）。
fn authenticode_verify(path: &Path) -> Result<AuthenticodeInfo> {
    if !wintrust_trusted(path) {
        return Ok(AuthenticodeInfo {
            trusted: false,
            signer: String::new(),
            detail: "WinVerifyTrust 未通过（无签名或证书链不受信任）".to_string(),
        });
    }
    let signer = signer_display_name(path)?;
    Ok(AuthenticodeInfo {
        trusted: true,
        signer,
        detail: String::new(),
    })
}

/// Authenticode 文件校验；返回码 0（`S_OK`）才算可信。
fn wintrust_trusted(path: &Path) -> bool {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);

    let file_info = WINTRUST_FILE_INFO {
        cbStruct: std::mem::size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(wide.as_ptr()),
        hFile: windows::Win32::Foundation::HANDLE::default(),
        pgKnownSubject: std::ptr::null_mut(),
    };
    // 全字段显式初始化（全零语义，与 WinTrust 文档一致）
    let mut trust_data = WINTRUST_DATA {
        cbStruct: std::mem::size_of::<WINTRUST_DATA>() as u32,
        pPolicyCallbackData: std::ptr::null_mut(),
        pSIPClientData: std::ptr::null_mut(),
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        // 向 Copy 字段写联合体分支是安全操作；读取由 WinVerifyTrust 完成
        Anonymous: WINTRUST_DATA_0 {
            pFile: &file_info as *const WINTRUST_FILE_INFO as *mut WINTRUST_FILE_INFO,
        },
        dwStateAction: WINTRUST_DATA_STATE_ACTION(0), // 不取状态对象，无需 STATEACTION_CLOSE 清理
        hWVTStateData: HANDLE::default(),
        pwszURLReference: PWSTR::null(),
        dwProvFlags: WINTRUST_DATA_PROVIDER_FLAGS(0),
        dwUIContext: WINTRUST_DATA_UICONTEXT(0),
        pSignatureSettings: std::ptr::null_mut(),
    };

    // WinVerifyTrust 返回 LONG：0 为可信，负值为各失败码
    let code = unsafe {
        WinVerifyTrust(
            HWND::default(),
            &WINTRUST_ACTION_GENERIC_VERIFY_V2 as *const _ as *mut _,
            &mut trust_data as *mut WINTRUST_DATA as *mut core::ffi::c_void,
        )
    };
    code == 0
}

/// 从文件的 Authenticode 签名中提取签名者显示名（如 "Microsoft Corporation"）。
fn signer_display_name(path: &Path) -> Result<String> {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);

    let mut encoding_type = CERT_QUERY_ENCODING_TYPE(0);
    let mut content_type = windows::Win32::Security::Cryptography::CERT_QUERY_CONTENT_TYPE(0);
    let mut format_type = windows::Win32::Security::Cryptography::CERT_QUERY_FORMAT_TYPE(0);
    let mut store = HCERTSTORE::default();
    let mut msg: *mut core::ffi::c_void = std::ptr::null_mut();
    let mut context: *mut core::ffi::c_void = std::ptr::null_mut();

    unsafe {
        CryptQueryObject(
            CERT_QUERY_OBJECT_FILE,
            wide.as_ptr() as *const core::ffi::c_void,
            CERT_QUERY_CONTENT_FLAG_ALL,
            CERT_QUERY_FORMAT_FLAG_ALL,
            0,
            Some(&mut encoding_type as *mut CERT_QUERY_ENCODING_TYPE),
            Some(&mut content_type as *mut _),
            Some(&mut format_type as *mut _),
            Some(&mut store as *mut HCERTSTORE),
            Some(&mut msg),
            Some(&mut context),
        )
        .map_err(|e| Error::Verify(format!("CryptQueryObject 失败: {e}")))?;
    }

    let result = (|| -> Result<String> {
        unsafe {
            // 取 PKCS#7 第一个签名者信息
            let mut len = 0u32;
            CryptMsgGetParam(msg, CMSG_SIGNER_INFO_PARAM, 0, None, &mut len)
                .map_err(|e| Error::Verify(format!("读取签名者信息失败: {e}")))?;
            let mut buf = vec![0u8; len as usize];
            CryptMsgGetParam(
                msg,
                CMSG_SIGNER_INFO_PARAM,
                0,
                Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
                &mut len,
            )
            .map_err(|e| Error::Verify(format!("读取签名者信息失败: {e}")))?;
            // SAFETY: 按字节把缓冲区复制进对齐的 CMSG_SIGNER_INFO；
            // 其中 blob 指针指向 CryptMsg 内部内存，在 msg 句柄存续期间有效
            let mut signer_info: CMSG_SIGNER_INFO = std::mem::zeroed();
            std::ptr::copy_nonoverlapping(
                buf.as_ptr(),
                &mut signer_info as *mut CMSG_SIGNER_INFO as *mut u8,
                std::mem::size_of::<CMSG_SIGNER_INFO>(),
            );

            // 用 Issuer + SerialNumber 在消息附带证书库中定位签名者证书
            // SAFETY: CERT_INFO 按 Win32 文档初始化为全零后填充两个查找字段
            let mut find_info: CERT_INFO = std::mem::zeroed();
            find_info.Issuer = signer_info.Issuer;
            find_info.SerialNumber = signer_info.SerialNumber;
            let cert: *mut CERT_CONTEXT = CertFindCertificateInStore(
                store,
                X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
                0,
                CERT_FIND_SUBJECT_CERT,
                Some(&find_info as *const CERT_INFO as *const core::ffi::c_void),
                None,
            );
            if cert.is_null() {
                return Err(Error::Verify("未在签名中找到签名者证书".to_string()));
            }
            // 找到的证书由 API 的内部上下文持有，用完必须释放
            let free_cert = |c: *mut CERT_CONTEXT| {
                let _ = CertFreeCertificateContext(Some(c));
            };

            let mut name_buf = [0u16; 512];
            let written = CertGetNameStringW(
                cert,
                CERT_NAME_SIMPLE_DISPLAY_TYPE,
                0,
                None,
                Some(&mut name_buf),
            );
            free_cert(cert);
            if written == 0 {
                return Err(Error::Verify("CertGetNameStringW 失败".to_string()));
            }
            let end = (written as usize).min(name_buf.len() - 1);
            Ok(String::from_utf16_lossy(&name_buf[..end])
                .trim_end_matches('\0')
                .trim()
                .to_string())
        }
    })();

    unsafe {
        let _ = CryptMsgClose(Some(msg));
        let _ = CertCloseStore(Some(store), 0);
        if !context.is_null() {
            // CryptQueryObject 的 ppvContext 同为 CERT_CONTEXT，需要释放
            let _ = CertFreeCertificateContext(Some(context as *const CERT_CONTEXT));
        }
    }
    result
}
