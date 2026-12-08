//! Persistent OAuth credentials on macOS. Account identifiers are hashed by the caller.

use anyhow::Result;
use zeroize::Zeroizing;

/// Whether this build supports secure persistence, without probing the Keychain.
pub fn available() -> bool {
    cfg!(target_os = "macos")
}

#[cfg(target_os = "macos")]
mod platform {
    //! Items are read and written through Apple's `/usr/bin/security` tool, as Go CLIs
    //! such as `gh` do. Keychain access control trusts the program that created an item,
    //! and an unsigned build counts as a new program every time it is rebuilt; going
    //! through the stable, Apple-signed `security` binary means one "Always Allow" lasts.
    //! The trade-off: any process running as this user can read the item with `security`.

    use super::*;
    use anyhow::{Context, anyhow, bail, ensure};
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
    use security_framework::passwords::{
        PasswordOptions, delete_generic_password, generic_password,
    };
    use std::{
        io::Write,
        process::{Command, Stdio},
    };

    const SERVICE: &str = "com.workgents.atlassian-mcp.oauth-v2.cli";
    /// Written by older builds through Security.framework; migrated on first read.
    const LEGACY_SERVICE: &str = "com.workgents.atlassian-mcp.oauth-v2";
    const SECURITY: &str = "/usr/bin/security";
    const ITEM_NOT_FOUND: i32 = 44; // `security` exit status for errSecItemNotFound
    const LEGACY_NOT_FOUND: i32 = -25300; // errSecItemNotFound
    const MAX_VALUE_BYTES: usize = 64 * 1024;
    /// `security -i` truncates command lines near 4 KiB, so long values span several items.
    const CHUNK_CHARS: usize = 3000;
    const MAX_CHUNKS: usize = MAX_VALUE_BYTES.div_ceil(CHUNK_CHARS * 3 / 4) + 1;
    const PREFIX: &str = "wg2:";

    fn check_size(value: &[u8]) -> Result<()> {
        ensure!(
            value.len() <= MAX_VALUE_BYTES,
            "OAuth credential exceeds the Keychain storage limit for this application"
        );
        Ok(())
    }

    /// Accounts and services go on a `security` command line; allow only plain IDs.
    fn check_id(id: &str) -> Result<()> {
        ensure!(
            id.len() <= 200
                && id.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')),
            "invalid Keychain account identifier"
        );
        Ok(())
    }

    fn part(account: &str, index: usize) -> String {
        if index == 0 {
            account.to_owned()
        } else {
            format!("{account}.part{index}")
        }
    }

    /// The first item holds `wg2:<count>:<chunk>`; the rest hold bare base64 chunks.
    fn split(value: &[u8]) -> Vec<Zeroizing<String>> {
        let encoded = Zeroizing::new(BASE64.encode(value));
        let chunks: Vec<&str> = if encoded.is_empty() {
            vec![""]
        } else {
            encoded
                .as_bytes()
                .chunks(CHUNK_CHARS)
                .map(|chunk| std::str::from_utf8(chunk).unwrap_or_default())
                .collect()
        };
        let count = chunks.len();
        chunks
            .into_iter()
            .enumerate()
            .map(|(i, chunk)| {
                Zeroizing::new(if i == 0 {
                    format!("{PREFIX}{count}:{chunk}")
                } else {
                    chunk.to_owned()
                })
            })
            .collect()
    }

    fn header(first: &str) -> Result<(usize, &str)> {
        let rest = first
            .strip_prefix(PREFIX)
            .context("unrecognised Keychain item format")?;
        let (count, chunk) = rest
            .split_once(':')
            .context("unrecognised Keychain item format")?;
        let count: usize = count.parse().context("unrecognised Keychain item format")?;
        ensure!(
            (1..=MAX_CHUNKS).contains(&count),
            "unrecognised Keychain item format"
        );
        Ok((count, chunk))
    }

    fn join(parts: &[Zeroizing<String>]) -> Result<Zeroizing<Vec<u8>>> {
        let (count, first) = header(parts.first().context("missing Keychain item")?)?;
        ensure!(parts.len() == count, "incomplete Keychain item");
        let mut encoded = Zeroizing::new(String::from(first));
        for part in &parts[1..] {
            encoded.push_str(part);
        }
        let value = Zeroizing::new(
            BASE64
                .decode(encoded.as_bytes())
                .map_err(|_| anyhow!("corrupt Keychain item"))?,
        );
        check_size(&value)?;
        Ok(value)
    }

    /// One item's password, or `None` if it does not exist. Never includes `security`'s
    /// stderr in errors: on failure it can echo the command, including the secret.
    fn read(account: &str) -> Result<Option<Zeroizing<String>>> {
        let out = Command::new(SECURITY)
            .args(["find-generic-password", "-s", SERVICE, "-a", account, "-w"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .context("running /usr/bin/security")?;
        let stdout = Zeroizing::new(out.stdout);
        match out.status.code() {
            Some(0) => {}
            Some(ITEM_NOT_FOUND) => return Ok(None),
            code => bail!("OAuth Keychain read failed (security exit {code:?})"),
        }
        let text = std::str::from_utf8(&stdout).map_err(|_| anyhow!("corrupt Keychain item"))?;
        Ok(Some(Zeroizing::new(
            text.strip_suffix('\n').unwrap_or(text).to_owned(),
        )))
    }

    fn read_all(account: &str) -> Result<Option<Vec<Zeroizing<String>>>> {
        let Some(first) = read(account)? else {
            return Ok(None);
        };
        let (count, _) = header(&first)?;
        let mut parts = vec![first];
        for index in 1..count {
            parts.push(read(&part(account, index))?.context("incomplete Keychain item")?);
        }
        Ok(Some(parts))
    }

    /// Run `security -i` with commands on stdin, so secrets never appear in argv.
    fn run_interactive(commands: &str) -> Result<()> {
        let mut child = Command::new(SECURITY)
            .arg("-i")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("running /usr/bin/security")?;
        child
            .stdin
            .take()
            .context("opening /usr/bin/security input")?
            .write_all(commands.as_bytes())?;
        child.wait()?;
        Ok(())
    }

    fn delete_parts(account: &str, from: usize) {
        for index in from..MAX_CHUNKS {
            let status = Command::new(SECURITY)
                .args(["delete-generic-password", "-s", SERVICE, "-a"])
                .arg(part(account, index))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if index > 0 && !matches!(status.map(|s| s.code()), Ok(Some(0))) {
                break;
            }
        }
    }

    pub fn load(account: &str) -> Result<Option<Zeroizing<Vec<u8>>>> {
        check_id(account)?;
        if let Some(parts) = read_all(account)? {
            return join(&parts).map(Some);
        }
        // A sign-in saved by an older build: reading it may prompt once more. Move it to
        // the `security`-managed item so later launches do not prompt.
        let legacy = match generic_password(PasswordOptions::new_generic_password(
            LEGACY_SERVICE,
            account,
        )) {
            Ok(value) => Zeroizing::new(value),
            Err(error) if error.code() == LEGACY_NOT_FOUND => return Ok(None),
            Err(error) => bail!("OAuth Keychain read failed (OSStatus {})", error.code()),
        };
        check_size(&legacy)?;
        save(account, &legacy)?;
        let _ = delete_generic_password(LEGACY_SERVICE, account);
        Ok(Some(legacy))
    }

    pub fn save(account: &str, value: &[u8]) -> Result<()> {
        check_size(value)?;
        check_id(account)?;
        let parts = split(value);
        let mut commands = Zeroizing::new(String::new());
        for (index, chunk) in parts.iter().enumerate() {
            // No `-T`: an item `security` creates already trusts `security`, and passing
            // `-T` again on an update is an ACL change, which macOS only allows after the
            // user types their login password (one prompt per item, every save).
            // Base64 and the `wg2:<n>:` header contain no spaces or quotes.
            commands.push_str(&format!(
                "add-generic-password -U -s {SERVICE} -a {} -w {}\n",
                part(account, index),
                chunk.as_str()
            ));
        }
        run_interactive(&commands)?;
        // `security -i` can exit 0 after a failed command, so confirm by reading back.
        let stored = read_all(account)?.context("OAuth Keychain write failed")?;
        ensure!(
            join(&stored)?.as_slice() == value,
            "OAuth Keychain write failed"
        );
        delete_parts(account, parts.len().max(1));
        Ok(())
    }

    pub fn forget(account: &str) -> Result<()> {
        check_id(account)?;
        delete_parts(account, 0);
        ensure!(
            read(account)?.is_none(),
            "OAuth Keychain delete failed; remove {SERVICE} in Keychain Access"
        );
        match delete_generic_password(LEGACY_SERVICE, account) {
            Ok(()) => Ok(()),
            Err(error) if error.code() == LEGACY_NOT_FOUND => Ok(()),
            Err(error) => Err(anyhow!(
                "OAuth Keychain delete failed (OSStatus {})",
                error.code()
            )),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn checks_value_size_without_keychain_access() {
            assert!(check_size(&vec![0; MAX_VALUE_BYTES]).is_ok());
            assert!(check_size(&vec![0; MAX_VALUE_BYTES + 1]).is_err());
        }

        #[test]
        fn loaded_value_type_redacts_debug() {
            let value = Zeroizing::new(vec![123u8]);
            assert!(!format!("{value:?}").contains("123"));
        }

        #[test]
        fn splits_long_values_into_line_safe_chunks_and_rejoins_them() {
            for len in [0, 1, 2249, 2250, 2251, 10_000, MAX_VALUE_BYTES] {
                let value: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
                let parts = split(&value);
                assert_eq!(
                    parts.len(),
                    (len.div_ceil(3) * 4).div_ceil(CHUNK_CHARS).max(1)
                );
                assert!(parts.iter().all(|p| p.len() <= CHUNK_CHARS + 16));
                assert!(parts.iter().all(|p| !p.contains([' ', '"', '\'', '\n'])));
                assert_eq!(join(&parts).unwrap().as_slice(), value.as_slice());
                assert!(join(&parts[..parts.len() - 1]).is_err() || parts.len() == 1);
            }
        }

        /// Writes and removes a disposable item in the login Keychain.
        #[test]
        #[ignore = "touches the real login Keychain"]
        fn round_trips_through_the_login_keychain() -> Result<()> {
            let account = "workgentsselftest0";
            let value: Vec<u8> = (0..10_000).map(|i| (i % 251) as u8).collect();
            save(account, &value)?;
            assert_eq!(
                load(account)?.as_deref().map(Vec::as_slice),
                Some(&value[..])
            );
            save(account, b"short")?;
            assert_eq!(
                load(account)?.as_deref().map(Vec::as_slice),
                Some(&b"short"[..])
            );
            assert!(
                read(&part(account, 1))?.is_none(),
                "stale chunk left behind"
            );
            forget(account)?;
            assert!(load(account)?.is_none());
            Ok(())
        }

        #[test]
        fn rejects_ids_that_could_change_the_command() {
            assert!(check_id("0f3a9c.part1").is_ok());
            for bad in ["", "a b", "a\nadd", "-w", "a\"b"] {
                assert!(check_id(bad).is_err(), "{bad:?}");
            }
            assert!(header("wg1:abc").is_err());
            assert!(header("wg2:0:abc").is_err());
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::*;

    pub fn load(_account: &str) -> Result<Option<Zeroizing<Vec<u8>>>> {
        Ok(None)
    }

    pub fn save(_account: &str, _value: &[u8]) -> Result<()> {
        Ok(())
    }

    pub fn forget(_account: &str) -> Result<()> {
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn persistence_is_disabled() {
            assert!(!available());
            save("test-account", b"test-value").unwrap();
            assert!(load("test-account").unwrap().is_none());
            forget("test-account").unwrap();
        }
    }
}

pub use platform::{forget, load, save};
