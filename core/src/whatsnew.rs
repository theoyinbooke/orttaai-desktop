//! What's New catalog shown once after an update.
//!
//! A port of the macOS `WhatsNewCatalog` + `WhatsNewCenter`: after an update,
//! the first time the window opens it shows the release's highlights (at most
//! three), one at a time. A fresh install skips it, since setup comes first.
//! The version counts as seen only when the card is closed
//! (`Settings::last_whats_new_version`), so quitting before it shows keeps it
//! for next time.

use serde::Serialize;
use std::cmp::Ordering;

/// The picture at the top of a card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "symbol", rename_all = "snake_case")]
pub enum Art {
    /// A milestone badge with rays.
    Milestones,
    /// A misheard word fixed to the right one.
    Learning,
    /// The sidebar's download ring.
    Updates,
    /// One of the UI's icons (`Icon` names) in the accent rings.
    Symbol(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Item {
    pub id: &'static str,
    /// Short: about four words.
    pub title: &'static str,
    /// One or two sentences.
    pub detail: &'static str,
    pub art: Art,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Release {
    pub version: &'static str,
    pub items: &'static [Item],
}

pub const MAX_ITEMS: usize = 3;
pub const MAX_TITLE_LENGTH: usize = 32;
pub const MAX_DETAIL_LENGTH: usize = 140;

/// What's New for each release, newest first. Every release adds an entry:
/// at most three highlights, the ones people will notice, in plain words.
pub const RELEASES: &[Release] = &[
    Release {
        version: "1.26.0",
        items: &[
            Item {
                id: "1.26.0-faster-polish",
                title: "Faster, sharper Polish Pro v3",
                detail: "Built-in Polish Pro v3 runs ~2x faster on GPU, ranks hints by usage, preserves casing, and catches dropped clauses or cut-off edits.",
                art: Art::Symbol("bolt"),
            },
            Item {
                id: "1.26.0-steady-sync",
                title: "Wi-Fi Link sync stays connected",
                detail: "Link now automatically rediscovers your Mac if its port or IP changes on home Wi-Fi, and Sync Now wakes it right away.",
                art: Art::Symbol("devices"),
            },
            Item {
                id: "1.26.0-instant-paste",
                title: "No more paste stalls on Windows",
                detail: "Dictating into Claude, T3 Code, and browsers skips slow clipboard formats and redundant UI checks so text lands without pauses.",
                art: Art::Updates,
            },
        ],
    },
    Release {
        version: "1.25.0",
        items: &[
            Item {
                id: "1.25.0-express-core",
                title: "Express Core in 14 languages",
                detail: "Cohere Transcribe 2.0 Nano now runs on your PC with automatic language detection and sharper accuracy across 14 languages.",
                art: Art::Symbol("globe"),
            },
            Item {
                id: "1.25.0-polish-built-in",
                title: "Polish Pro v3, built in",
                detail: "Our 291 MB polish model now runs inside Orttaai, so clean dictation and voice edits work without Ollama or LM Studio.",
                art: Art::Symbol("bolt"),
            },
            Item {
                id: "1.25.0-finds-your-mac",
                title: "Finds your Mac more reliably",
                detail: "Link now finds your Mac even when Wi-Fi or Windows Firewall blocks Bonjour. Update your Mac to Orttaai 1.25 too.",
                art: Art::Symbol("devices"),
            },
        ],
    },
    Release {
        version: "1.24.0",
        items: &[
            Item {
                id: "1.24.0-polish-pro-v3",
                title: "OrttaKey Polish Pro v3",
                detail: "Our 291 MB custom polish model cleans dictation, respects your Words, and handles voice edits in one fast pass on your local AI server.",
                art: Art::Symbol("bolt"),
            },
            Item {
                id: "1.24.0-resilient-downloads",
                title: "Steadier model downloads",
                detail: "Downloads honor managed HF_ENDPOINT mirrors, detect Wi-Fi login or firewall block pages immediately, and resume right where they stopped.",
                art: Art::Updates,
            },
            Item {
                id: "1.24.0-unified-version",
                title: "One version across devices",
                detail: "Orttaai on Windows and Linux now shares version 1.24.0 with Mac, iPhone, and Android so every device stays cleanly in step.",
                art: Art::Milestones,
            },
        ],
    },
    Release {
        version: "0.8.2",
        items: &[Item {
            id: "0.8.2-windows-arm64",
            title: "Native Windows on Arm",
            detail: "Orttaai now ships a native ARM64 Windows installer for Snapdragon X and Surface Laptop Ultra PCs, with faster on-device speech.",
            art: Art::Symbol("bolt"),
        }],
    },
    Release {
        version: "0.8.1",
        items: &[Item {
            id: "0.8.1-quick-paste",
            title: "Text lands right away",
            detail: "Dictations into Claude, VS Code and other Electron apps no longer pause for seconds before the text appears.",
            art: Art::Symbol("bolt"),
        }],
    },
    Release {
        version: "0.8.0",
        items: &[
            Item {
                id: "0.8-live-segments-word-boost",
                title: "Long dictations finish sooner",
                detail: "Decode while I speak now works with Word Boost: your words are decoded at each pause, so only the last few seconds are left.",
                art: Art::Symbol("bolt"),
            },
            Item {
                id: "0.8-intel-speed",
                title: "Quicker on Intel laptops",
                detail: "Dictation no longer waits behind an outdated decode, and the speed test now checks Word Boost and faster integer maths too.",
                art: Art::Symbol("speedometer"),
            },
            Item {
                id: "0.8-sound-anchors",
                title: "Fixes learn how words sound",
                detail: "Correct a name once and Orttaai learns its sound: say the name and you get it, say the everyday word and it stays.",
                art: Art::Symbol("mic"),
            },
        ],
    },
    Release {
        version: "0.7.1",
        items: &[
            Item {
                id: "0.7.1-speed-test-card",
                title: "Faster dictation in one click",
                detail: "Run the speed test from the card that follows. It runs in the background and sets the fastest option for this PC.",
                art: Art::Symbol("speedometer"),
            },
        ],
    },
    Release {
        version: "0.7.0",
        items: &[
            Item {
                id: "0.7-speed-test",
                title: "Find your fastest setting",
                detail: "Model › Performance › Speed Test times your speech model on this PC and keeps the fastest thread count.",
                art: Art::Symbol("speedometer"),
            },
        ],
    },
    Release {
        version: "0.6.0",
        items: &[
            Item {
                id: "0.6-express-pro",
                title: "Meet Express Pro",
                detail: "Fluid Speech Pro, the Mac's Express Pro model, in 25 European languages. Choose it in Model › Express Model.",
                art: Art::Symbol("bolt"),
            },
            Item {
                id: "0.6-languages",
                title: "Every Express language",
                detail: "Settings › Dictation lists all 25 Express languages, and Word Boost now runs on English only.",
                art: Art::Symbol("globe"),
            },
            Item {
                id: "0.6-speed",
                title: "Faster on Intel PCs",
                detail: "Speech uses your fast cores, and Windows no longer slows Orttaai down while another app is in front.",
                art: Art::Symbol("speedometer"),
            },
        ],
    },
    Release {
        version: "0.5.0",
        items: &[
            Item {
                id: "0.5-right-shift",
                title: "Tap Right Shift to edit",
                detail: "Tap Right Shift, say how to change your text, and tap again. Turn it on in Settings › Text.",
                art: Art::Symbol("keyboard"),
            },
            Item {
                id: "0.5-instruction",
                title: "Edit with your dictation key",
                detail: "Select text, press your dictation shortcut and say “make this shorter”. Anything else still replaces it.",
                art: Art::Symbol("edit"),
            },
            Item {
                id: "0.5-last-dictation",
                title: "Fix what you just said",
                detail: "With nothing selected, the edit key changes your last dictation, like “make that more formal”.",
                art: Art::Symbol("restart"),
            },
        ],
    },
    Release {
        version: "0.4.0",
        items: &[
            Item {
                id: "0.4-link",
                title: "Linked with your Mac",
                detail: "Link this PC in Devices to share dictations, Words and snippets with Orttaai on your Mac, and through it your iPhone.",
                art: Art::Symbol("devices"),
            },
            Item {
                id: "0.4-fluid",
                title: "The Mac's Express model",
                detail: "Express now runs Fluid Speech Mini, as on the Mac: fewer mistakes with names and with other voices in the room.",
                art: Art::Symbol("mic"),
            },
            Item {
                id: "0.4-where",
                title: "Where you said it",
                detail: "History shows which device each dictation came from, and Top Apps gives every app one name on every device.",
                art: Art::Symbol("laptop"),
            },
        ],
    },
    Release {
    version: "0.3.0",
    items: &[
        Item {
            id: "0.3-dictation",
            title: "Dictation, rebuilt",
            detail: "Hands-free with silence stop, the Express engine, text cleanup, Polish and voice edits. Say it once and it lands right.",
            art: Art::Symbol("mic"),
        },
        Item {
            id: "0.3-memory",
            title: "Ask your own words",
            detail: "Chat AI answers from your dictations, and the Memory Graph maps the people, projects and ideas you talk about.",
            art: Art::Symbol("graph"),
        },
        Item {
            id: "0.3-progress",
            title: "Watch yourself grow",
            detail: "Analytics with Tone of Voice, badges to unlock and share, and Coach for one habit at a time, in the Mac app's design.",
            art: Art::Milestones,
        },
    ],
    },
];

/// Compare dotted versions numerically ("0.10.0" > "0.9.2"); a missing part
/// counts as 0, and any non-numeric suffix ("-beta") is ignored.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    fn parts(v: &str) -> Vec<u64> {
        v.trim()
            .trim_start_matches(['v', 'V'])
            .split('.')
            .map(|p| {
                p.chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse()
                    .unwrap_or(0)
            })
            .collect()
    }
    let (pa, pb) = (parts(a), parts(b));
    for i in 0..pa.len().max(pb.len()) {
        match pa.get(i).unwrap_or(&0).cmp(pb.get(i).unwrap_or(&0)) {
            Ordering::Equal => continue,
            other => return other,
        }
    }
    Ordering::Equal
}

pub fn release_for(version: &str) -> Option<&'static Release> {
    RELEASES
        .iter()
        .find(|r| compare_versions(r.version, version) == Ordering::Equal)
}

/// What to do at launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Already seen this version: nothing to do.
    Nothing,
    /// A fresh install, a downgrade, or a release without notes: record the
    /// version as seen without showing anything.
    MarkSeen,
    /// Show these notes; mark seen when the card closes.
    Show(&'static Release),
}

/// `is_existing_user` (setup already done) tells an update from a first
/// install when no version was recorded (every version before What's New).
pub fn evaluate(current: &str, last_seen: Option<&str>, is_existing_user: bool) -> Decision {
    evaluate_in(RELEASES, current, last_seen, is_existing_user)
}

pub fn evaluate_in(
    catalog: &'static [Release],
    current: &str,
    last_seen: Option<&str>,
    is_existing_user: bool,
) -> Decision {
    if last_seen == Some(current) {
        return Decision::Nothing;
    }
    let updated = match last_seen {
        Some(seen) => compare_versions(current, seen) == Ordering::Greater,
        None => is_existing_user,
    };
    let notes = catalog
        .iter()
        .find(|r| compare_versions(r.version, current) == Ordering::Equal)
        .filter(|r| !r.items.is_empty());
    match (updated, notes) {
        (true, Some(release)) => Decision::Show(release),
        _ => Decision::MarkSeen,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_follows_the_rules() {
        let mut ids = std::collections::HashSet::new();
        for r in RELEASES {
            assert!(
                !r.items.is_empty() && r.items.len() <= MAX_ITEMS,
                "{}",
                r.version
            );
            for i in r.items {
                assert!(i.title.chars().count() <= MAX_TITLE_LENGTH, "{}", i.id);
                assert!(i.detail.chars().count() <= MAX_DETAIL_LENGTH, "{}", i.id);
                assert!(ids.insert(i.id), "duplicate id {}", i.id);
            }
        }
        for pair in RELEASES.windows(2) {
            assert_eq!(
                compare_versions(pair[0].version, pair[1].version),
                Ordering::Greater
            );
        }
        assert!(release_for("0.3.0").is_some());
    }

    #[test]
    fn versions_compare_numerically() {
        assert_eq!(compare_versions("0.10.0", "0.9.9"), Ordering::Greater);
        assert_eq!(compare_versions("0.3", "0.3.0"), Ordering::Equal);
        assert_eq!(compare_versions("v1.2.3", "1.2.4"), Ordering::Less);
        assert_eq!(compare_versions("0.3.0-beta", "0.3.0"), Ordering::Equal);
    }

    static TEST_CATALOG: &[Release] = &[Release {
        version: "2.0.0",
        items: &[Item {
            id: "2.0-a",
            title: "A",
            detail: "B",
            art: Art::Updates,
        }],
    }];

    #[test]
    fn shows_once_after_an_update_only() {
        let c = TEST_CATALOG;
        // Updated from an older version → show.
        assert_eq!(
            evaluate_in(c, "2.0.0", Some("1.9.0"), true),
            Decision::Show(&c[0])
        );
        // Already seen → nothing.
        assert_eq!(
            evaluate_in(c, "2.0.0", Some("2.0.0"), true),
            Decision::Nothing
        );
        // Fresh install (no record, setup not done) → mark seen silently.
        assert_eq!(evaluate_in(c, "2.0.0", None, false), Decision::MarkSeen);
        // Existing user from before What's New (no record) → show.
        assert_eq!(evaluate_in(c, "2.0.0", None, true), Decision::Show(&c[0]));
        // Downgrade → mark seen, don't show.
        assert_eq!(
            evaluate_in(c, "2.0.0", Some("2.1.0"), true),
            Decision::MarkSeen
        );
        // A release without notes → mark seen.
        assert_eq!(
            evaluate_in(c, "2.0.1", Some("2.0.0"), true),
            Decision::MarkSeen
        );
    }
}
