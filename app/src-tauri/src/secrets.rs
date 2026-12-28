//! API keys live in Windows' own credential store (Credential Manager), one
//! entry per backend: `LiteHands/anthropic`, `LiteHands/cloud_openai`,
//! `LiteHands/openai_compatible`.
//!
//! Never in settings.json, never in a log, never in an error text. There is no
//! fallback to a file: if Windows refuses, the key is not kept and the caller
//! says so. A key is only ever handed to the backend that sends it.
//!
//! A key belongs to the address it was typed for. The address stands with it in
//! the store (as the entry's user name), and [`key`] gives it out for that
//! address only: whoever moves on to another server never sends it the old key.

/// The entry's name in Credential Manager for a backend kind.
///
/// `LITEHANDS_CRED_PREFIX` puts the entries under another name. That is for
/// tests: a test run on the owner's PC writes into the owner's real store, and
/// must not touch the entry their own LiteHands uses.
pub fn target(kind: &str) -> String {
    let prefix = std::env::var("LITEHANDS_CRED_PREFIX").ok().filter(|p| !p.trim().is_empty());
    format!("{}/{kind}", prefix.as_deref().unwrap_or("LiteHands"))
}

/// Whom a key belongs to: the server's address in one spelling, or "LiteHands"
/// for a service at its own address (Anthropic, OpenAI).
fn owner(address: Option<&str>) -> String {
    let a = address.unwrap_or("").trim().trim_end_matches('/');
    let a = a.strip_suffix("/v1").unwrap_or(a).trim_end_matches('/');
    if a.is_empty() { "LiteHands".to_string() } else { a.to_ascii_lowercase() }
}

/// Which backend kinds may have a key at all.
pub fn takes_key(kind: &str) -> bool {
    matches!(kind, "anthropic" | "cloud_openai" | "openai_compatible" | "basalt")
}

#[cfg(windows)]
mod store {
    use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, GetLastError};
    use windows_sys::Win32::Security::Credentials::{
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW, CredWriteW,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn set(target: &str, owner: &str, secret: &str) -> Result<(), String> {
        let mut name = wide(target);
        let mut user = wide(owner);
        let blob = secret.as_bytes();
        let cred = CREDENTIALW {
            Flags: 0,
            Type: CRED_TYPE_GENERIC,
            TargetName: name.as_mut_ptr(),
            Comment: std::ptr::null_mut(),
            LastWritten: unsafe { std::mem::zeroed() },
            CredentialBlobSize: blob.len() as u32,
            CredentialBlob: blob.as_ptr() as *mut u8,
            // This PC and this Windows user only; it does not roam.
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            AttributeCount: 0,
            Attributes: std::ptr::null_mut(),
            TargetAlias: std::ptr::null_mut(),
            UserName: user.as_mut_ptr(),
        };
        if unsafe { CredWriteW(&cred, 0) } == 0 {
            return Err(format!("Windows did not keep the key (error {})", unsafe { GetLastError() }));
        }
        Ok(())
    }

    /// The entry's owner and its key.
    pub fn get(target: &str) -> Result<Option<(String, String)>, String> {
        let name = wide(target);
        let mut out: *mut CREDENTIALW = std::ptr::null_mut();
        if unsafe { CredReadW(name.as_ptr(), CRED_TYPE_GENERIC, 0, &mut out) } == 0 {
            let code = unsafe { GetLastError() };
            return if code == ERROR_NOT_FOUND { Ok(None) } else { Err(format!("Windows did not give the key back (error {code})")) };
        }
        // SAFETY: CredReadW succeeded, so `out` points at one CREDENTIALW that
        // stays valid until CredFree below.
        let (owner, secret) = unsafe {
            let c = &*out;
            let mut owner = Vec::new();
            if !c.UserName.is_null() {
                let mut p = c.UserName;
                while *p != 0 {
                    owner.push(*p);
                    p = p.add(1);
                }
            }
            let bytes = if c.CredentialBlob.is_null() { &[][..] } else { std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize) };
            (String::from_utf16_lossy(&owner), String::from_utf8(bytes.to_vec()))
        };
        unsafe { CredFree(out as *const _) };
        secret.map(|s| Some((owner, s))).map_err(|_| "the kept key is not text".to_string())
    }

    pub fn delete(target: &str) -> Result<(), String> {
        let name = wide(target);
        if unsafe { CredDeleteW(name.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
            let code = unsafe { GetLastError() };
            if code != ERROR_NOT_FOUND {
                return Err(format!("Windows did not remove the key (error {code})"));
            }
        }
        Ok(())
    }
}

#[cfg(not(windows))]
mod store {
    pub fn set(_: &str, _: &str, _: &str) -> Result<(), String> {
        Err("keys can only be kept on Windows".into())
    }
    pub fn get(_: &str) -> Result<Option<(String, String)>, String> {
        Ok(None)
    }
    pub fn delete(_: &str) -> Result<(), String> {
        Ok(())
    }
}

/// Keep the key for a backend kind at this address. An empty key removes it.
pub fn set_key(kind: &str, address: Option<&str>, key: &str) -> Result<(), String> {
    if !takes_key(kind) {
        return Err(format!("the {kind} backend takes no key"));
    }
    let key = key.trim();
    if key.is_empty() { store::delete(&target(kind)) } else { store::set(&target(kind), &owner(address), key) }
}

/// The key kept for a backend kind at THIS address, if any. Read failures count
/// as "none": the backend then says that a key is missing, which is what the
/// user must fix.
pub fn key(kind: &str, address: Option<&str>) -> Option<String> {
    given_out(store::get(&target(kind)).ok().flatten(), address)
}

/// A kept key, for its own address only.
fn given_out(kept: Option<(String, String)>, address: Option<&str>) -> Option<String> {
    kept.filter(|(whose, k)| !k.is_empty() && *whose == owner(address)).map(|(_, k)| k)
}

/// The address a kept key belongs to, for the window. Never the key.
pub fn kept_for(kind: &str) -> Option<String> {
    store::get(&target(kind)).ok().flatten().filter(|(_, k)| !k.is_empty()).map(|(whose, _)| whose)
}

/// Whether a key is kept, without handing it out (for the window).
pub fn has_key(kind: &str, address: Option<&str>) -> bool {
    key(kind, address).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_kinds() {
        assert_eq!(target("anthropic"), "LiteHands/anthropic");
        assert!(takes_key("openai_compatible") && takes_key("cloud_openai") && takes_key("anthropic"));
        assert!(!takes_key("claude_cli"));
        assert!(set_key("claude_cli", None, "x").is_err());
    }

    #[test]
    fn a_key_is_given_out_for_its_own_address_only() {
        let kept = |a: Option<&str>| Some((owner(a), "sk-of-server-x".to_string()));
        let x = Some("http://192.168.1.20:1234");
        assert_eq!(given_out(kept(x), x).as_deref(), Some("sk-of-server-x"));
        assert_eq!(given_out(kept(x), Some(" HTTP://192.168.1.20:1234/v1/ ")).as_deref(), Some("sk-of-server-x"), "the same server, spelled differently");
        for other in [Some("http://127.0.0.1:1234"), Some("http://192.168.1.20:12345"), Some("http://192.168.1.200:1234"), Some("https://192.168.1.20:1234"), Some(""), None] {
            assert_eq!(given_out(kept(x), other), None, "{other:?} is another server");
        }
        // A cloud key belongs to the service itself, not to an address put in its place.
        assert_eq!(given_out(kept(None), None).as_deref(), Some("sk-of-server-x"));
        assert_eq!(given_out(kept(None), x), None);
        assert_eq!(given_out(Some((owner(x), String::new())), x), None);
    }

    /// Writes into the real credential store of the Windows user who runs it,
    /// under a name of its own, and removes it again. Ignored by default: run
    /// it by name when the store itself is what is being tried.
    #[test]
    #[ignore]
    fn a_key_goes_into_windows_credential_store_and_comes_back() {
        let name = format!("LiteHands/test-{}", std::process::id());
        assert_eq!(store::get(&name).unwrap(), None);
        let entry = |o: &str, k: &str| Some((o.to_string(), k.to_string()));
        store::set(&name, "http://127.0.0.1:9", "sk-test-not-a-real-key").unwrap();
        assert_eq!(store::get(&name).unwrap(), entry("http://127.0.0.1:9", "sk-test-not-a-real-key"));
        store::set(&name, "LiteHands", "second").unwrap();
        assert_eq!(store::get(&name).unwrap(), entry("LiteHands", "second"));
        store::delete(&name).unwrap();
        assert_eq!(store::get(&name).unwrap(), None);
        store::delete(&name).unwrap();
    }
}
