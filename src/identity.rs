//! Which application this library is, to the desktop.
//!
//! The desktop files everything it keeps for an application (KDE its shortcut
//! component, GNOME its stored shortcuts, Hyprland the first half of a `global`
//! bind target) under the application id registered with the portal. That id
//! belongs to the HOST: Astra's editions have different ones, so the daemon names
//! it through [`crate::hotkey_set_app_id`] before `hotkey_init2`. A daemon that
//! predates that call never names one and stays what it always was,
//! [`DEFAULT_APP_ID`].

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use once_cell::sync::Lazy;
use parking_lot::RwLock;

/// The id used until the host names its own: the one every release built before
/// `hotkey_set_app_id` existed is known by.
pub const DEFAULT_APP_ID: &str = "tech.knicetech.astra-daemon";

#[derive(Clone, Debug, PartialEq, Eq)]
struct Identity {
    app_id: String,
    /// The id this application was known by before, if its old name must go on
    /// working where a PERSON wrote it down (their Hyprland config).
    former: Option<String>,
}

static IDENTITY: Lazy<RwLock<Identity>> = Lazy::new(|| {
    RwLock::new(Identity {
        app_id: DEFAULT_APP_ID.to_string(),
        former: None,
    })
});

impl Identity {
    /// `None` when an id is not one ([`is_app_id`]). A former id equal to the new one
    /// is no former id: two sessions under one id would register every shortcut twice.
    fn named(app_id: &str, former: Option<&str>) -> Option<Self> {
        let well_formed = is_app_id(app_id) && former.is_none_or(is_app_id);
        well_formed.then(|| Self {
            app_id: app_id.to_string(),
            former: former.filter(|f| *f != app_id).map(str::to_string),
        })
    }
}

/// Name the application. `false`, and nothing changes, when an id is malformed.
pub fn set(app_id: &str, former: Option<&str>) -> bool {
    match Identity::named(app_id, former) {
        Some(identity) => {
            *IDENTITY.write() = identity;
            true
        }
        None => false,
    }
}

/// The id the application registers its shortcuts under.
pub fn app_id() -> String {
    IDENTITY.read().app_id.clone()
}

/// The id it was known by before, while that must go on working.
pub fn former() -> Option<String> {
    IDENTITY.read().former.clone()
}

/// The consent dialog's own window id: the application's with its last word
/// replaced (`<name>-daemon` → `<name>.hotkeyconsent`), so the dialog is told from
/// the daemon in a window rule.
pub fn consent_dialog_id(app_id: &str) -> String {
    let name = app_id.strip_suffix("-daemon").unwrap_or(app_id);
    format!("{name}.hotkeyconsent")
}

/// Whether `id` is shaped like an application id: dot-separated words of ASCII
/// letters, digits, `_` and `-`, at least two of them.
///
/// SECURITY: the id is written into the generated Hyprland config, whose legacy
/// dialect has no escape mechanism, so anything else (a quote, a newline, a space)
/// is refused here, at the one door it comes in through.
fn is_app_id(id: &str) -> bool {
    id.len() <= 255
        && id.split('.').count() >= 2
        && id.split('.').all(|word| {
            !word.is_empty()
                && word
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_malformed_name_is_no_name() {
        for bad in [
            "",
            "astra",
            "ai..astra",
            ".astra",
            "ai.minice.astra\nexec = x",
            "ai.minice.\"astra",
            "ai.minice.astra daemon",
        ] {
            assert_eq!(Identity::named(bad, None), None, "{bad:?}");
            assert_eq!(
                Identity::named("ai.minice.astra-daemon", Some(bad)),
                None,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_former_name_is_kept_unless_it_is_the_same_one() {
        let moved = Identity::named("ai.minice.astra-daemon", Some(DEFAULT_APP_ID)).unwrap();
        assert_eq!(moved.app_id, "ai.minice.astra-daemon");
        assert_eq!(moved.former.as_deref(), Some(DEFAULT_APP_ID));
        let same = Identity::named(DEFAULT_APP_ID, Some(DEFAULT_APP_ID)).unwrap();
        assert_eq!(same.former, None);
    }

    /// A host that never names itself is the one it always was.
    #[test]
    fn a_silent_host_keeps_the_old_name() {
        assert_eq!(app_id(), DEFAULT_APP_ID);
        assert_eq!(former(), None);
    }

    #[test]
    fn the_consent_dialog_keeps_the_id_it_had_under_the_default_name() {
        assert_eq!(
            consent_dialog_id(DEFAULT_APP_ID),
            "tech.knicetech.astra.hotkeyconsent"
        );
        assert_eq!(
            consent_dialog_id("ai.minice.astra-daemon"),
            "ai.minice.astra.hotkeyconsent"
        );
    }
}
