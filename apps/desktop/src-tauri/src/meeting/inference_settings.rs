//! OS-backed credentials for optional cloud meeting inference.
//!
//! The API key is intentionally never returned to the renderer or persisted in app settings.

use serde::Serialize;

#[cfg(target_os = "macos")]
const SERVICE: &str = "app.openkrisp.desktop.meeting-inference";
#[cfg(target_os = "macos")]
const ACCOUNT: &str = "openai-api-key";

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InferenceStatus {
    pub(crate) open_ai_available: bool,
    pub(crate) open_ai_key_configured: bool,
}

pub(crate) fn status() -> Result<InferenceStatus, String> {
    #[cfg(target_os = "macos")]
    {
        let mut search = security_framework::item::ItemSearchOptions::new();
        search
            .class(security_framework::item::ItemClass::generic_password())
            .service(SERVICE)
            .account(ACCOUNT)
            .load_attributes(true);
        match search.search() {
            Ok(items) => Ok(InferenceStatus {
                open_ai_available: true,
                open_ai_key_configured: !items.is_empty(),
            }),
            Err(error) if error.code() == -25300 => Ok(InferenceStatus {
                open_ai_available: true,
                open_ai_key_configured: false,
            }),
            Err(_) => Err(
                "Could not access the macOS Keychain. Unlock Keychain Access and try again."
                    .to_owned(),
            ),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(InferenceStatus {
            open_ai_available: false,
            open_ai_key_configured: false,
        })
    }
}

pub(crate) fn set_key(api_key: String) -> Result<InferenceStatus, String> {
    let api_key = api_key.trim().to_owned();
    if api_key.is_empty()
        || api_key.len() > 512
        || api_key
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err("Enter a valid OpenAI API key.".to_owned());
    }
    #[cfg(target_os = "macos")]
    {
        security_framework::passwords::set_generic_password(SERVICE, ACCOUNT, api_key.as_bytes())
            .map_err(|_| "Could not save the OpenAI key to the macOS Keychain. Unlock Keychain Access and try again.".to_owned())?;
        status()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = api_key;
        Err("OpenAI meeting inference is available only on macOS.".to_owned())
    }
}

pub(crate) fn delete_key() -> Result<InferenceStatus, String> {
    #[cfg(target_os = "macos")]
    {
        match security_framework::passwords::delete_generic_password(SERVICE, ACCOUNT) {
            Ok(()) => status(),
            Err(error) if error.code() == -25300 => status(),
            Err(_) => Err(
                "Could not update the macOS Keychain. Unlock Keychain Access and try again."
                    .to_owned(),
            ),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(InferenceStatus {
            open_ai_available: false,
            open_ai_key_configured: false,
        })
    }
}

pub(crate) fn openai_key() -> Result<String, super::notes_extraction::NotesError> {
    #[cfg(target_os = "macos")]
    {
        let key = security_framework::passwords::get_generic_password(SERVICE, ACCOUNT).map_err(
            |error| {
                if error.code() == -25300 {
                    super::notes_extraction::NotesError::OpenAiKeyRequired
                } else {
                    super::notes_extraction::NotesError::OpenAiUnavailable
                }
            },
        )?;
        String::from_utf8(key)
            .ok()
            .filter(|key| !key.trim().is_empty())
            .ok_or(super::notes_extraction::NotesError::OpenAiKeyRequired)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(super::notes_extraction::NotesError::OpenAiUnsupported)
    }
}
