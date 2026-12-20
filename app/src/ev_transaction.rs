// SPDX-License-Identifier: GPL-3.0-only
//
// The car charger's transaction state, kept in a file. A charge point holds a
// transaction until it is stopped, so a driver restart must not forget it, and
// the ids the driver gives out must not repeat after a restart.
//
// (Ported from Hannes Westman's fork: github.com/klaparp/local-control-for-emaldo.)

use std::path::Path;

use crate::ocpp::TransactionState;

const FILE_NAME: &str = "ev_transactions.json";

/// The saved state, or an empty one when there is no file. An unreadable file
/// is reported: starting from empty could give out an id the charge point
/// already holds.
pub fn load(dir: &Path) -> TransactionState {
    let path = dir.join(FILE_NAME);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return TransactionState::default()
        }
        Err(err) => {
            eprintln!(
                "ocpp: cannot read {}: {err}; starting without a saved transaction",
                path.display()
            );
            return TransactionState::default();
        }
    };
    serde_json::from_str(&text).unwrap_or_else(|err| {
        eprintln!(
            "ocpp: cannot parse {}: {err}; starting without a saved transaction",
            path.display()
        );
        TransactionState::default()
    })
}

/// Writes the state through a temporary file, so a power cut leaves either
/// the old or the new file, never a half-written one.
pub fn save(dir: &Path, state: TransactionState) -> Result<(), String> {
    let path = dir.join(FILE_NAME);
    let temp = dir.join(format!("{FILE_NAME}.tmp"));
    let text = serde_json::to_string(&state).map_err(|err| err.to_string())?;
    std::fs::write(&temp, text).map_err(|err| format!("{}: {err}", temp.display()))?;
    std::fs::rename(&temp, &path).map_err(|err| format!("{}: {err}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("lce-ev-transaction-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_saved_state_is_loaded_back() {
        let dir = folder("roundtrip");
        let state = TransactionState {
            last_issued: 7,
            open: Some(7),
            finished: false,
        };
        save(&dir, state).unwrap();
        assert_eq!(load(&dir), state);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_file_means_an_empty_state() {
        let dir = folder("missing");
        assert_eq!(load(&dir), TransactionState::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_file_does_not_stop_the_driver() {
        let dir = folder("damaged");
        std::fs::write(dir.join(FILE_NAME), "{not json").unwrap();
        assert_eq!(load(&dir), TransactionState::default());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
