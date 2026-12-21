use nv_keys::{
    Action, ActionGroup, BindError, Key, KeyCombo, KeyStore, Keymap, KeysError, Modifiers, Preset,
    ReachableSurface, SCHEMA, StateSet, StudioState, actions_for_cli, actions_for_mcp,
    actions_for_tray, is_reserved, path_from_config_home, path_from_env_vars,
};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nv-keys-test-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn action_table_ids_and_metadata_are_consistent() {
    let mut ids = BTreeSet::new();
    let mut names = BTreeSet::new();
    for action in Action::ALL {
        let info = action.info();
        assert!(!info.id.is_empty());
        assert!(!info.name.is_empty());
        assert!(!info.description.is_empty());
        assert!(!info.states.is_empty());
        assert!(ids.insert(info.id), "duplicate id: {}", info.id);
        assert!(names.insert(info.name), "duplicate name: {}", info.name);
        assert_eq!(Action::from_id(info.id), Some(action));
    }
    assert_eq!(Action::from_id("does.not.exist"), None);
    for group in ActionGroup::ALL {
        assert!(!Keymap::actions_in_group(group).is_empty());
    }
}

#[test]
fn builtin_presets_have_no_collisions_or_warnings() {
    for preset in Preset::ALL {
        let km = Keymap::from_preset(preset);
        let collisions = km.all_collisions();
        assert!(
            collisions.is_empty(),
            "preset {preset} had collisions: {collisions:?}"
        );
        assert!(km.warnings().is_empty());
        assert!(!km.is_modified());
        assert_eq!(km.display_name(), preset.name());
    }
}

#[test]
fn norse_voice_and_like_a_daw_match_spec() {
    let nv = Keymap::from_preset(Preset::NorseVoice);
    assert_eq!(
        nv.resolve(StudioState::StudioIdle, KeyCombo::plain(Key::Space)),
        Some(Action::TransportPlayStop)
    );
    assert_eq!(
        nv.resolve(StudioState::Recording, KeyCombo::plain(Key::Space)),
        Some(Action::TransportPauseNoPrompter)
    );
    assert_eq!(
        nv.resolve(
            StudioState::RecordingWithPrompter,
            KeyCombo::plain(Key::Space)
        ),
        Some(Action::PrompterNext)
    );
    assert_eq!(
        nv.resolve(StudioState::Paused, KeyCombo::plain(Key::Space)),
        Some(Action::TransportPauseNoPrompter)
    );
    assert_eq!(
        nv.resolve(StudioState::Recording, KeyCombo::plain(Key::M)),
        Some(Action::MarkersAdd)
    );
    assert_eq!(
        nv.resolve(StudioState::Recording, KeyCombo::shift(Key::M)),
        Some(Action::MixerMuteMic)
    );
    assert_eq!(
        nv.resolve(StudioState::OtherTab, KeyCombo::plain(Key::M)),
        Some(Action::MixerMuteApp)
    );
    // Esc never stops recording.
    for state in [
        StudioState::Recording,
        StudioState::RecordingWithPrompter,
        StudioState::Paused,
    ] {
        assert_eq!(nv.resolve(state, KeyCombo::plain(Key::Escape)), None);
    }

    let daw = Keymap::from_preset(Preset::LikeADaw);
    assert_eq!(
        daw.resolve(StudioState::StudioIdle, KeyCombo::plain(Key::Space)),
        Some(Action::TransportPlayStop)
    );
    assert_eq!(
        daw.resolve(StudioState::Recording, KeyCombo::plain(Key::Space)),
        Some(Action::TransportStop)
    );
    assert_eq!(
        daw.resolve(
            StudioState::RecordingWithPrompter,
            KeyCombo::plain(Key::Space)
        ),
        Some(Action::TransportStop)
    );
    assert_eq!(
        daw.resolve(StudioState::Recording, KeyCombo::ctrl(Key::Space)),
        Some(Action::TransportPauseResume)
    );
    assert_eq!(
        daw.resolve(
            StudioState::RecordingWithPrompter,
            KeyCombo::plain(Key::PageDown)
        ),
        Some(Action::PrompterNext)
    );
}

#[test]
fn collision_check_separates_overlapping_and_disjoint_states() {
    let nv = Keymap::from_preset(Preset::NorseVoice);
    let space = KeyCombo::plain(Key::Space);
    let check = nv.check_bind(Action::TransportPauseResume, space);
    assert!(!check.is_clean());
    assert!(check.reserved.is_none());

    // Collides in RecordingWithPrompter (against PrompterNext), not in StudioIdle ("Not recording").
    let prompter_conflict = check
        .collisions
        .iter()
        .find(|c| c.existing == Action::PrompterNext)
        .expect("collision with PrompterNext");
    assert_eq!(
        prompter_conflict.overlapping_states,
        StateSet::RECORDING_WITH_PROMPTER
    );
    assert!(
        check
            .collisions
            .iter()
            .all(|c| !c.overlapping_states.contains(StudioState::StudioIdle))
    );

    // Play or stop in StudioIdle is reported as a non-colliding disjoint use.
    assert!(
        check
            .disjoint_uses
            .iter()
            .any(|d| d.action == Action::TransportPlayStop)
    );

    // Disjoint binding succeeds cleanly (F25 on StudioIdle + F25 on RecordingWithPrompter).
    let mut km = nv.clone();
    let f25 = KeyCombo::plain(Key::F25);
    km.add_key(Action::EditExport, f25).unwrap();
    km.add_key(Action::PrompterNext, f25).unwrap();
    assert!(km.all_collisions().is_empty());
}

#[test]
fn bind_replacing_moves_conflicting_key_and_resolves_collisions() {
    let mut km = Keymap::from_preset(Preset::NorseVoice);
    let space = KeyCombo::plain(Key::Space);
    assert!(matches!(
        km.add_key(Action::TransportPauseResume, space),
        Err(BindError::Collision(_))
    ));

    let removed_from = km
        .bind_replacing(Action::TransportPauseResume, space)
        .unwrap();
    assert!(removed_from.contains(&Action::PrompterNext));
    assert!(removed_from.contains(&Action::TransportPauseNoPrompter));
    assert!(!km.keys_for(Action::PrompterNext).contains(&space));
    assert!(km.keys_for(Action::TransportPauseResume).contains(&space));
    assert!(km.all_collisions().is_empty());
}

#[test]
fn reserved_keys_are_refused() {
    let mut km = Keymap::from_preset(Preset::NorseVoice);
    let reserved = [
        KeyCombo::plain(Key::Tab),
        KeyCombo::shift(Key::Tab),
        KeyCombo::plain(Key::F6),
        KeyCombo::shift(Key::F6),
        KeyCombo::ctrl(Key::Q),
    ];
    for key in reserved {
        assert!(is_reserved(key).is_some(), "expected reserved: {key}");
        let check = km.check_bind(Action::MarkersAdd, key);
        assert!(!check.is_clean());
        assert!(check.reserved.is_some());
        assert!(matches!(
            km.add_key(Action::MarkersAdd, key),
            Err(BindError::Reserved { .. })
        ));
        assert!(matches!(
            km.bind_replacing(Action::MarkersAdd, key),
            Err(BindError::Reserved { .. })
        ));
    }
    // Non-reserved variants of Tab/F6/Q are allowed.
    assert!(is_reserved(KeyCombo::ctrl(Key::Tab)).is_none());
    assert!(is_reserved(KeyCombo::plain(Key::Q)).is_none());
}

#[test]
fn foot_pedals_work_as_normal_key_combinations() {
    let mut km = Keymap::from_preset(Preset::NorseVoice);
    let f13 = KeyCombo::parse("F13").unwrap();
    let f24 = KeyCombo::parse("F24").unwrap();
    let shift_f35 = KeyCombo::parse("Shift+F35").unwrap();

    // F13..=F24 are bound to SoundboardSlot1..=12 by default and resolve across all states.
    assert_eq!(
        km.resolve(StudioState::Recording, f13),
        Some(Action::SoundboardSlot1)
    );
    assert_eq!(
        km.resolve(StudioState::RecordingWithPrompter, f24),
        Some(Action::SoundboardSlot12)
    );

    // Binding F13 to PrompterNext via add_key detects the overlap with SoundboardSlot1.
    assert!(matches!(
        km.add_key(Action::PrompterNext, f13),
        Err(BindError::Collision(_))
    ));

    // Foot pedals can be reassigned cleanly to prompter or transport/retake keys.
    km.bind_replacing(Action::PrompterNext, f13).unwrap();
    km.bind_replacing(Action::PrompterRetake, f24).unwrap();
    km.add_key(Action::MarkersAdd, shift_f35).unwrap();

    assert_eq!(
        km.resolve(StudioState::RecordingWithPrompter, f13),
        Some(Action::PrompterNext)
    );
    assert_eq!(
        km.resolve(StudioState::RecordingWithPrompter, f24),
        Some(Action::PrompterRetake)
    );
    assert_eq!(
        km.resolve(StudioState::Recording, shift_f35),
        Some(Action::MarkersAdd)
    );
    assert!(km.keys_for(Action::SoundboardSlot1).is_empty());
    assert!(km.keys_for(Action::SoundboardSlot12).is_empty());

    // Transport retake can also be bound to a pedal key once unbound from its default slot.
    let f14 = KeyCombo::parse("F14").unwrap();
    km.bind_replacing(Action::TransportRetakeMarker, f14)
        .unwrap();
    assert_eq!(
        km.resolve(StudioState::Recording, f14),
        Some(Action::TransportRetakeMarker)
    );

    let toml = km.to_toml();
    let back = Keymap::from_toml(&toml).unwrap();
    assert_eq!(back, km);
    assert_eq!(back.to_toml(), toml);
}

#[test]
fn key_parsing_and_formatting_round_trip() {
    let cases = [
        ("space", "Space"),
        ("Page Down", "PageDown"),
        ("arrowright", "Right"),
        ("esc", "Escape"),
        ("Ctrl+=", "Ctrl+="),
        ("Ctrl+-", "Ctrl+-"),
        ("ctrl+shift+e", "Ctrl+Shift+E"),
        ("Alt+ArrowLeft", "Alt+Left"),
        ("Ctrl++", "Ctrl+Plus"),
        (",", ","),
        (".", "."),
        ("f13", "F13"),
        ("Num4", "4"),
    ];
    for (input, expected) in cases {
        let parsed = KeyCombo::parse(input).unwrap_or_else(|e| panic!("{input}: {e}"));
        assert_eq!(parsed.to_string(), expected);
        assert_eq!(KeyCombo::parse(&parsed.to_string()).unwrap(), parsed);
    }

    let combo = KeyCombo::new(
        Modifiers {
            ctrl: true,
            shift: true,
            alt: true,
            super_key: true,
        },
        Key::F14,
    );
    assert_eq!(combo.to_string(), "Ctrl+Shift+Alt+Super+F14");
    assert_eq!(KeyCombo::parse(&combo.to_string()).unwrap(), combo);
    assert!(KeyCombo::parse("").is_err());
    assert!(KeyCombo::parse("Hyper+A").is_err());
    assert!(KeyCombo::parse("Ctrl+NotAKey").is_err());
}

#[test]
fn search_warnings_and_reset_work() {
    let mut km = Keymap::from_preset(Preset::NorseVoice);
    let space_matches = km.search("space");
    assert!(space_matches.contains(&Action::TransportPlayStop));
    assert!(space_matches.contains(&Action::PrompterNext));
    assert!(space_matches.contains(&Action::TransportPlaySelection));
    assert!(!space_matches.contains(&Action::MarkersAdd));

    // Removing Stop recording triggers a non-blocking warning.
    assert!(km.remove_key(Action::TransportStop, KeyCombo::plain(Key::S)));
    assert!(km.is_modified());
    assert_eq!(km.display_name(), "Norse Voice (changed)");
    let warnings = km.warnings();
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0].action, Action::TransportStop);
    assert!(warnings[0].message.contains("Stop recording has no key"));

    // Resetting single action restores it and clears warning.
    km.reset_action(Action::TransportStop).unwrap();
    assert!(!km.is_modified());
    assert!(km.warnings().is_empty());

    // Switching presets via reset_all.
    km.reset_all(Some(Preset::LikeADaw));
    assert_eq!(km.base(), Preset::LikeADaw);
    assert_eq!(km.display_name(), "Like a DAW");
}

#[test]
fn keys_toml_round_trip_is_byte_identical_even_when_unbound() {
    for preset in Preset::ALL {
        let km = Keymap::from_preset(preset);
        let toml1 = km.to_toml();
        assert!(toml1.contains(&format!("schema = {SCHEMA}")));
        let parsed = Keymap::from_toml(&toml1).unwrap();
        assert_eq!(parsed, km);
        assert_eq!(parsed.to_toml(), toml1);
    }

    let mut custom = Keymap::from_preset(Preset::NorseVoice);
    custom.remove_key(Action::TransportRecord, KeyCombo::plain(Key::R));
    custom
        .add_key(Action::PrompterNext, KeyCombo::plain(Key::F25))
        .unwrap();
    let toml1 = custom.to_toml();
    let back = Keymap::from_toml(&toml1).unwrap();
    assert!(back.keys_for(Action::TransportRecord).is_empty());
    assert_eq!(back.to_toml(), toml1);

    // Strict validation errors.
    let bad_schema = toml1.replace("schema = 1", "schema = 99");
    assert!(matches!(
        Keymap::from_toml(&bad_schema),
        Err(KeysError::UnsupportedSchema(99))
    ));
    let no_schema = toml1.replacen("schema = 1\n", "", 1);
    assert!(matches!(
        Keymap::from_toml(&no_schema),
        Err(KeysError::Parse(_))
    ));
    let bad_action = toml1.replace("prompter.next", "prompter.teleport");
    assert!(matches!(
        Keymap::from_toml(&bad_action),
        Err(KeysError::UnknownAction(_))
    ));
}

#[test]
fn import_skips_unknown_actions_and_keys_and_reports_changes() {
    let current = Keymap::from_preset(Preset::NorseVoice);
    let snippet = r#"
schema = 1
base = "norse-voice"

[[bind]]
action = "prompter.next"
keys = ["Space", "PageDown", "F25", "NotAKey", "Ctrl+Q"]

[[bind]]
action = "unknown.future.action"
keys = ["F26"]
"#;

    let report = current.import_toml(snippet).unwrap();
    assert_eq!(report.unknown_actions, vec!["unknown.future.action"]);
    assert_eq!(report.skipped_keys.len(), 1);
    assert_eq!(report.skipped_keys[0].raw_key, "NotAKey");
    assert_eq!(report.rejected_reserved.len(), 1);
    assert_eq!(report.rejected_reserved[0].key, KeyCombo::ctrl(Key::Q));
    assert!(report.collisions.is_empty());
    assert_eq!(report.changes.len(), 1);
    assert_eq!(report.changes[0].action, Action::PrompterNext);
    assert!(
        report
            .keymap
            .keys_for(Action::PrompterNext)
            .contains(&KeyCombo::plain(Key::F25))
    );
}

#[test]
fn xdg_path_resolution_respects_env_var_rules() {
    assert_eq!(
        path_from_env_vars(Some(OsStr::new("/xdg/cfg")), Some(OsStr::new("/home/x"))),
        Some(PathBuf::from("/xdg/cfg/norse-voice/keys.toml"))
    );
    assert_eq!(
        path_from_env_vars(Some(OsStr::new("")), Some(OsStr::new("/home/x"))),
        Some(PathBuf::from("/home/x/.config/norse-voice/keys.toml"))
    );
    assert_eq!(
        path_from_env_vars(None, Some(OsStr::new("/home/x"))),
        Some(PathBuf::from("/home/x/.config/norse-voice/keys.toml"))
    );
    assert_eq!(path_from_env_vars(None, None), None);
    assert_eq!(
        path_from_config_home(&PathBuf::from("/cfg")),
        PathBuf::from("/cfg/norse-voice/keys.toml")
    );
}

#[test]
fn keystore_saves_loads_exports_imports_and_avoids_symlinks() {
    let dir = TempDir::new("store");
    let keys_path = path_from_config_home(&dir.0);
    let store = KeyStore::new(&keys_path);

    // Missing file loads None / default.
    assert_eq!(store.load().unwrap(), None);
    assert_eq!(store.load_or_default().unwrap(), Keymap::default());

    let mut km = Keymap::from_preset(Preset::LikeADaw);
    km.add_key(Action::PrompterNext, KeyCombo::plain(Key::F25))
        .unwrap();
    store.save(&km).unwrap();
    assert_eq!(store.load().unwrap(), Some(km.clone()));

    // No temporary files remain beside keys.toml.
    let entries: Vec<_> = std::fs::read_dir(keys_path.parent().unwrap())
        .unwrap()
        .collect();
    assert_eq!(entries.len(), 1);

    // Export and import round-trip.
    let export_path = dir.0.join("exported-keys.toml");
    store.export_to(&km, &export_path).unwrap();
    let imported = store
        .import_from(&Keymap::from_preset(Preset::NorseVoice), &export_path)
        .unwrap();
    assert_eq!(imported.keymap, km);

    // Symlink target is never overwritten by atomic save.
    let link_target = dir.0.join("do-not-touch.txt");
    std::fs::write(&link_target, "keep").unwrap();
    let link_file = dir.0.join("linked-keys.toml");
    std::os::unix::fs::symlink(&link_target, &link_file).unwrap();
    let linked_store = KeyStore::new(&link_file);
    linked_store.save(&km).unwrap();
    assert_eq!(std::fs::read_to_string(&link_target).unwrap(), "keep");
}

#[test]
fn reachability_metadata_is_consistent_for_every_action() {
    for action in Action::ALL {
        let info = action.info();
        assert_eq!(info.surfaces, action.surfaces());

        let surfaces = action.reachable_surfaces();
        assert_eq!(surfaces.first(), Some(&ReachableSurface::Keyboard));

        if let Some(tray) = action.tray() {
            assert!(!tray.label.trim().is_empty());
            assert_eq!(action.tray_label(), Some(tray.label));
            assert!(surfaces.contains(&ReachableSurface::Tray));
        } else {
            assert_eq!(action.tray_label(), None);
            assert!(!surfaces.contains(&ReachableSurface::Tray));
        }

        if let Some(cli) = action.cli() {
            assert!(!cli.command.trim().is_empty());
            assert!(cli.invocation.starts_with("norse-voice-ctl "));
            assert!(cli.invocation.contains(cli.command));
            assert_eq!(action.cli_command(), Some(cli.command));
            assert!(surfaces.contains(&ReachableSurface::Cli));
        } else {
            assert_eq!(action.cli_command(), None);
            assert!(!surfaces.contains(&ReachableSurface::Cli));
        }

        if let Some(mcp) = action.mcp() {
            assert!(!mcp.tool.trim().is_empty());
            assert!(!mcp.safety_note.trim().is_empty());
            assert_eq!(action.mcp_tool(), Some(mcp.tool));
            assert!(surfaces.contains(&ReachableSurface::Mcp));
        } else {
            assert_eq!(action.mcp_tool(), None);
            assert!(!surfaces.contains(&ReachableSurface::Mcp));
        }

        assert_eq!(
            action.is_ui_only(),
            action.tray().is_none() && action.cli().is_none() && action.mcp().is_none()
        );
    }

    assert_eq!(actions_for_cli(), Action::actions_for_cli());
    assert_eq!(actions_for_tray(), Action::actions_for_tray());
    assert_eq!(actions_for_mcp(), Action::actions_for_mcp());
    assert!(!actions_for_cli().is_empty());
    assert!(!actions_for_tray().is_empty());
    assert!(!actions_for_mcp().is_empty());
}

#[test]
fn cli_tray_and_mcp_surfaces_enforce_studio_safety_rules() {
    // Recording can never be started from the tray (D17.29).
    assert_eq!(Action::TransportRecord.tray(), None);
    assert!(!actions_for_tray().contains(&Action::TransportRecord));

    // Exact norse-voice-ctl studio subcommands match Wave 3 CLI (`crates/nv-cli/src/studio.rs`).
    let expected_studio_cli = [
        (Action::TransportRecord, "studio record", true),
        (Action::TransportPauseResume, "studio pause", false),
        (Action::TransportPauseNoPrompter, "studio pause", false),
        (Action::TransportResumePreroll, "studio resume", true),
        (
            Action::TransportRetakeMarker,
            "studio resume --mode pick-up",
            true,
        ),
        (Action::TransportStop, "studio stop", false),
        (Action::MarkersAdd, "studio marker", false),
        (Action::PrompterRetake, "studio retake", false),
        (Action::EditExport, "studio export", false),
    ];
    for (action, subcommand, confirm) in expected_studio_cli {
        let cli = action.cli().expect("expected CLI reachability");
        assert_eq!(cli.command, subcommand, "action {action}");
        assert_eq!(cli.requires_confirmation, confirm, "action {action}");
    }

    // All studio, soundboard, and device/profile CLI actions are in actions_for_cli().
    for action in actions_for_cli() {
        let cmd = action.cli_command().unwrap();
        assert!(
            cmd.starts_with("studio ")
                || cmd.starts_with("soundboard ")
                || cmd == "set"
                || cmd == "save",
            "unexpected CLI command {cmd:?} on {action}"
        );
    }

    // Confirmation rules on MCP match D17.10 / D17.29.
    assert_eq!(
        Action::TransportRecord.mcp_tool(),
        Some("record_request_start")
    );
    assert!(Action::TransportRecord.mcp().unwrap().requires_confirmation);
    assert_eq!(
        Action::TransportResumePreroll.mcp_tool(),
        Some("record_request_resume")
    );
    assert!(
        Action::TransportResumePreroll
            .mcp()
            .unwrap()
            .requires_confirmation
    );
    assert_eq!(
        Action::TransportPauseResume.mcp_tool(),
        Some("record_pause")
    );
    assert!(
        !Action::TransportPauseResume
            .mcp()
            .unwrap()
            .requires_confirmation
    );
    assert_eq!(Action::TransportStop.mcp_tool(), Some("record_stop"));
    assert!(!Action::TransportStop.mcp().unwrap().requires_confirmation);
    assert_eq!(Action::MarkersAdd.mcp_tool(), Some("record_marker"));
    assert_eq!(Action::EditCut.mcp_tool(), Some("cut"));
    assert_eq!(
        Action::EditCutBeforePlayhead.mcp_tool(),
        Some("cut_before_playhead")
    );
    assert_eq!(
        Action::EditCutAfterPlayhead.mcp_tool(),
        Some("cut_after_playhead")
    );
    assert_eq!(Action::EditSplit.mcp_tool(), Some("split_part"));
    assert_eq!(Action::EditUndo.mcp_tool(), Some("undo_assistant_edit"));
    assert_eq!(Action::EditExport.mcp_tool(), Some("export_take"));
    assert_eq!(Action::MixerMuteMic.mcp_tool(), Some("mute"));
    assert_eq!(Action::WindowSaveProfile.mcp_tool(), Some("save_profile"));

    // Tray studio controls.
    assert_eq!(Action::TransportStop.tray_label(), Some("Stop recording"));
    assert_eq!(Action::MarkersAdd.tray_label(), Some("Add marker"));
    assert_eq!(Action::MixerMuteMic.tray_label(), Some("Mute"));

    // Navigation, view, and tab switching are UI-only.
    assert!(Action::NavPlayheadBack.is_ui_only());
    assert!(Action::ViewZoomIn.is_ui_only());
    assert!(Action::WindowTabStudio.is_ui_only());
}

#[test]
fn markdown_and_text_exports_cover_all_groups_presets_and_foot_pedals() {
    for preset in Preset::ALL {
        let km = Keymap::from_preset(preset);
        let md = km.export_markdown();
        let txt = km.export_text();

        assert_eq!(md, preset.export_markdown());
        assert_eq!(txt, preset.export_text());

        // Deterministic output.
        assert_eq!(km.export_markdown(), md);
        assert_eq!(km.export_text(), txt);

        // Every group and every action appears in both formats.
        for group in ActionGroup::ALL {
            assert!(
                md.contains(&format!("## {}", group.label())),
                "markdown missing group {}",
                group.label()
            );
            assert!(
                txt.contains(group.label()),
                "text missing group {}",
                group.label()
            );
        }
        for action in Action::ALL {
            assert!(md.contains(action.name()), "md missing {}", action.id());
            assert!(md.contains(action.id()), "md missing id {}", action.id());
            assert!(
                md.contains(&action.states().label()),
                "md missing states for {}",
                action.id()
            );
            assert!(txt.contains(action.name()), "txt missing {}", action.id());
            assert!(txt.contains(action.id()), "txt missing id {}", action.id());
            if let Some(cmd) = action.cli_command() {
                assert!(md.contains(cmd), "md missing CLI {cmd}");
                assert!(txt.contains(cmd), "txt missing CLI {cmd}");
            }
            if let Some(tool) = action.mcp_tool() {
                assert!(md.contains(tool), "md missing MCP {tool}");
                assert!(txt.contains(tool), "txt missing MCP {tool}");
            }
            if let Some(tray) = action.tray_label() {
                assert!(md.contains(tray), "md missing Tray {tray}");
                assert!(txt.contains(tray), "txt missing Tray {tray}");
            }
        }
    }

    // Preset differences show up clearly.
    let nv_md = Preset::NorseVoice.export_markdown();
    let daw_md = Preset::LikeADaw.export_markdown();
    assert!(nv_md.contains("Norse Voice"));
    assert!(daw_md.contains("Like a DAW"));
    assert!(daw_md.contains("`Ctrl+Space`"));
    assert!(nv_md.contains("`Space`, `PageDown`, `Right`"));

    // Modified keymap with collision-free foot-pedal binding + backtick escaping.
    let mut custom = Keymap::from_preset(Preset::NorseVoice);
    custom
        .add_key(Action::PrompterNext, KeyCombo::plain(Key::F25))
        .unwrap();
    custom
        .add_key(Action::MarkersAdd, KeyCombo::plain(Key::Backtick))
        .unwrap();
    assert!(custom.all_collisions().is_empty());

    let custom_md = custom.export_markdown();
    let custom_txt = custom.export_text();
    assert!(custom_md.contains("Norse Voice (changed)"));
    assert!(custom_md.contains("`F13`"));
    assert!(custom_md.contains("`F25`"));
    assert!(custom_md.contains("`` ` ``"));
    assert!(custom_md.contains("(default: `M`)"));
    assert!(custom_md.contains("F25"));
    assert!(custom_txt.contains("Norse Voice (changed)"));
    assert!(custom_txt.contains("F13"));
    assert!(custom_txt.contains("F25"));
    assert!(custom_txt.contains("(default: M)"));
}

#[test]
fn soundboard_actions_resolve_across_all_states_without_studio_collisions() {
    let slot_actions = [
        (Action::SoundboardSlot1, Key::F13, "soundboard.slot.1"),
        (Action::SoundboardSlot2, Key::F14, "soundboard.slot.2"),
        (Action::SoundboardSlot3, Key::F15, "soundboard.slot.3"),
        (Action::SoundboardSlot4, Key::F16, "soundboard.slot.4"),
        (Action::SoundboardSlot5, Key::F17, "soundboard.slot.5"),
        (Action::SoundboardSlot6, Key::F18, "soundboard.slot.6"),
        (Action::SoundboardSlot7, Key::F19, "soundboard.slot.7"),
        (Action::SoundboardSlot8, Key::F20, "soundboard.slot.8"),
        (Action::SoundboardSlot9, Key::F21, "soundboard.slot.9"),
        (Action::SoundboardSlot10, Key::F22, "soundboard.slot.10"),
        (Action::SoundboardSlot11, Key::F23, "soundboard.slot.11"),
        (Action::SoundboardSlot12, Key::F24, "soundboard.slot.12"),
    ];

    for preset in [Preset::NorseVoice, Preset::LikeADaw] {
        let km = Keymap::from_preset(preset);
        assert!(km.all_collisions().is_empty());

        for (action, key, id) in slot_actions {
            assert_eq!(action.id(), id);
            assert_eq!(action.group(), ActionGroup::Soundboard);
            assert_eq!(action.states(), StateSet::GLOBAL);

            let combo = KeyCombo::parse(&key.to_string()).unwrap();
            assert_eq!(combo, KeyCombo::plain(key));
            for state in StudioState::ALL {
                assert_eq!(km.resolve(state, combo), Some(action));
            }
        }

        let stop_all = KeyCombo::parse("Ctrl+Shift+Backspace").unwrap();
        for state in StudioState::ALL {
            assert_eq!(km.resolve(state, stop_all), Some(Action::SoundboardStopAll));
        }

        let tab_sb = KeyCombo::ctrl(Key::Num3);
        for state in StudioState::ALL {
            assert_eq!(km.resolve(state, tab_sb), Some(Action::WindowTabSoundboard));
        }
    }
}

#[test]
fn soundboard_rejects_collisions_with_recording_studio_keys() {
    let mut km = Keymap::from_preset(Preset::NorseVoice);

    // Critical Recording studio keys must never collide with soundboard actions.
    let protected = [
        (KeyCombo::plain(Key::R), StateSet::EDITING),
        (KeyCombo::plain(Key::P), StateSet::RECORDING_OR_PAUSED),
        (KeyCombo::plain(Key::S), StateSet::RECORDING_OR_PAUSED),
        (KeyCombo::plain(Key::Space), StateSet::STUDIO_ALWAYS),
        (
            KeyCombo::plain(Key::M),
            StateSet::STUDIO_ALWAYS.union(StateSet::OTHER_TAB),
        ),
        (KeyCombo::shift(Key::M), StateSet::STUDIO_ALWAYS),
        (
            KeyCombo::plain(Key::Backspace),
            StateSet::RECORDING_NO_PROMPTER_OR_PAUSED.union(StateSet::RECORDING_WITH_PROMPTER),
        ),
    ];

    for target in [
        Action::SoundboardSlot1,
        Action::SoundboardStopAll,
        Action::SoundboardToggleMute,
        Action::SoundboardDuck,
        Action::SoundboardBankNext,
    ] {
        for (combo, expected_overlap) in protected {
            let check = km.check_bind(target, combo);
            assert!(
                !check.is_clean(),
                "expected {combo} to collide when binding to {target}"
            );
            let actual_overlap = check
                .collisions
                .iter()
                .fold(StateSet::EMPTY, |acc, c| acc.union(c.overlapping_states));
            assert_eq!(
                actual_overlap, expected_overlap,
                "overlap mismatch for {combo} on {target}"
            );
            assert!(matches!(
                km.add_key(target, combo),
                Err(BindError::Collision(_))
            ));
        }
    }
}

#[test]
fn soundboard_cli_and_mcp_reachability_match_spec() {
    for slot in [
        Action::SoundboardSlot1,
        Action::SoundboardSlot6,
        Action::SoundboardSlot12,
    ] {
        assert_eq!(slot.tray(), None);
        let cli = slot.cli().expect("slot CLI reachability");
        assert_eq!(cli.command, "soundboard play");
        assert!(!cli.requires_confirmation);
        let mcp = slot.mcp().expect("slot MCP reachability");
        assert_eq!(mcp.tool, "soundboard_play");
        assert!(!mcp.requires_confirmation);
        assert!(mcp.safety_note.contains("2 starts/s"));
    }

    let stop_cli = Action::SoundboardStopAll.cli().unwrap();
    assert_eq!(stop_cli.command, "soundboard stop-all");
    assert!(!stop_cli.requires_confirmation);
    let stop_mcp = Action::SoundboardStopAll.mcp().unwrap();
    assert_eq!(stop_mcp.tool, "soundboard_stop_all");
    assert!(!stop_mcp.requires_confirmation);

    assert_eq!(
        Action::SoundboardToggleMute.cli_command(),
        Some("soundboard level")
    );
    assert_eq!(
        Action::SoundboardToggleMute.mcp_tool(),
        Some("soundboard_set_level")
    );
    assert_eq!(
        Action::SoundboardDuck.cli_command(),
        Some("soundboard level")
    );
    assert_eq!(
        Action::SoundboardDuck.mcp_tool(),
        Some("soundboard_set_level")
    );

    assert_eq!(
        Action::SoundboardBankPrev.cli_command(),
        Some("soundboard bank")
    );
    assert_eq!(
        Action::SoundboardBankNext.cli_command(),
        Some("soundboard bank")
    );
    assert_eq!(
        Action::SoundboardBank1.cli_command(),
        Some("soundboard bank")
    );
    assert_eq!(
        Action::SoundboardBank8.cli_command(),
        Some("soundboard bank")
    );
    assert_eq!(Action::SoundboardBank1.mcp(), None);

    assert!(Action::SoundboardCueOnly.is_ui_only());
    assert!(Action::WindowTabSoundboard.is_ui_only());
}

#[test]
fn window_tab_actions_and_shortcuts_follow_d17_36_order() {
    let expected = [
        (
            Action::WindowTabDevice,
            "window.tab_device",
            "Go to Device tab",
            Key::Num1,
        ),
        (
            Action::WindowTabStudio,
            "window.tab_studio",
            "Go to Recording studio tab",
            Key::Num2,
        ),
        (
            Action::WindowTabSoundboard,
            "window.tab_soundboard",
            "Go to Soundboard tab",
            Key::Num3,
        ),
        (
            Action::WindowTabProfiles,
            "window.tab_profiles",
            "Go to Profiles tab",
            Key::Num4,
        ),
        (
            Action::WindowTabSettings,
            "window.tab_settings",
            "Go to Settings tab",
            Key::Num5,
        ),
    ];

    let window_actions = Keymap::actions_in_group(ActionGroup::Window);
    let tab_actions: Vec<Action> = window_actions
        .iter()
        .copied()
        .filter(|a| a.id().starts_with("window.tab_"))
        .collect();
    assert_eq!(
        tab_actions,
        expected.map(|(a, _, _, _)| a),
        "ActionGroup::Window tab actions must follow D17.36 order"
    );

    for preset in Preset::ALL {
        let km = Keymap::from_preset(preset);
        let md = km.export_markdown();
        let txt = km.export_text();
        let mut prev_md_pos = 0;
        let mut prev_txt_pos = 0;

        for (action, id, name, key) in expected {
            let combo = KeyCombo::ctrl(key);
            assert_eq!(action.id(), id);
            assert_eq!(action.name(), name);
            assert!(action.is_ui_only());
            assert_eq!(action.states(), StateSet::GLOBAL);
            assert_eq!(
                preset.bindings_for(action),
                vec![combo],
                "{preset}: {action} should bind to {combo}"
            );
            assert_eq!(km.keys_for(action), &[combo]);
            for state in StudioState::ALL {
                assert_eq!(
                    km.resolve(state, combo),
                    Some(action),
                    "{preset} in {state}: {combo} should resolve to {action}"
                );
            }

            let md_pos = md.find(id).expect("tab action in markdown export");
            assert!(md_pos >= prev_md_pos, "{preset}: markdown tab order");
            prev_md_pos = md_pos;

            let txt_pos = txt.find(id).expect("tab action in text export");
            assert!(txt_pos >= prev_txt_pos, "{preset}: text tab order");
            prev_txt_pos = txt_pos;
        }
    }
}

#[test]
fn pads_13_to_16_exist_and_have_no_default_key() {
    let slots = [
        (Action::SoundboardSlot13, "soundboard.slot.13", 13),
        (Action::SoundboardSlot14, "soundboard.slot.14", 14),
        (Action::SoundboardSlot15, "soundboard.slot.15", 15),
        (Action::SoundboardSlot16, "soundboard.slot.16", 16),
    ];
    for (action, id, n) in slots {
        assert_eq!(action.id(), id);
        assert_eq!(Action::from_id(id), Some(action));
        assert_eq!(action.name(), format!("Play soundboard pad {n}"));
        assert_eq!(action.group(), ActionGroup::Soundboard);
        assert_eq!(action.states(), StateSet::GLOBAL);
        assert_eq!(action.cli_command(), Some("soundboard play"));
        assert_eq!(action.mcp_tool(), Some("soundboard_play"));
        for preset in Preset::ALL {
            assert!(Keymap::from_preset(preset).keys_for(action).is_empty());
        }
    }
    assert_eq!(Action::ALL.len(), 98);
    let ids: std::collections::HashSet<_> = Action::ALL.iter().map(|a| a.id()).collect();
    assert_eq!(ids.len(), Action::ALL.len(), "ids stay unique");
}

#[test]
fn numpad_pads_puts_pads_on_the_number_keys_and_changes_nothing_else() {
    assert_eq!(Preset::parse("Numpad pads"), Some(Preset::NumpadPads));
    assert_eq!(Preset::parse("numpad-pads"), Some(Preset::NumpadPads));
    assert_eq!(Preset::NumpadPads.name(), "Numpad pads");
    assert_eq!(Preset::NumpadPads.id(), "numpad-pads");

    let km = Keymap::from_preset(Preset::NumpadPads);
    assert!(km.all_collisions().is_empty());
    let pads = [
        (Action::SoundboardSlot1, Key::Num1),
        (Action::SoundboardSlot2, Key::Num2),
        (Action::SoundboardSlot3, Key::Num3),
        (Action::SoundboardSlot4, Key::Num4),
        (Action::SoundboardSlot5, Key::Num5),
        (Action::SoundboardSlot6, Key::Num6),
        (Action::SoundboardSlot7, Key::Num7),
        (Action::SoundboardSlot8, Key::Num8),
        (Action::SoundboardSlot9, Key::Num9),
        (Action::SoundboardSlot10, Key::Num0),
    ];
    for (action, key) in pads {
        assert_eq!(km.keys_for(action), [KeyCombo::plain(key)]);
        for state in StudioState::ALL {
            assert_eq!(km.resolve(state, KeyCombo::plain(key)), Some(action));
        }
    }
    // Pads 11 and 12 keep their F23 and F24; 13 to 16 have no key.
    assert_eq!(
        km.keys_for(Action::SoundboardSlot11),
        [KeyCombo::plain(Key::F23)]
    );
    assert!(km.keys_for(Action::SoundboardSlot16).is_empty());

    // Everything outside the pads is the Norse Voice default.
    let nv = Keymap::from_preset(Preset::NorseVoice);
    for action in Action::ALL {
        if pads.iter().any(|(a, _)| *a == action)
            || matches!(action, Action::SoundboardSlot11 | Action::SoundboardSlot12)
        {
            continue;
        }
        assert_eq!(km.keys_for(action), nv.keys_for(action), "{action}");
    }

    // Round trip through keys.toml keeps the base.
    let parsed = Keymap::from_toml(&km.to_toml()).unwrap();
    assert_eq!(parsed.base(), Preset::NumpadPads);
    assert_eq!(parsed, km);
}

#[test]
fn stop_all_is_not_the_x_session_killer_in_any_preset() {
    let zap = KeyCombo::ctrl_alt(Key::Backspace);
    for preset in Preset::ALL {
        let km = Keymap::from_preset(preset);
        assert!(!km.keys_for(Action::SoundboardStopAll).contains(&zap));
        assert_eq!(
            km.keys_for(Action::SoundboardStopAll),
            [KeyCombo::ctrl_shift(Key::Backspace)]
        );
        assert_eq!(km.resolve(StudioState::Soundboard, zap), None);
    }
}

#[test]
fn reserved_key_reasons_do_not_promise_what_the_app_lacks() {
    for key in [
        KeyCombo::plain(Key::F6),
        KeyCombo::shift(Key::F6),
        KeyCombo::ctrl(Key::Q),
    ] {
        let why = is_reserved(key).unwrap();
        assert!(why.contains("kept free"), "{why}");
        assert!(!why.contains("Mixer, Tracks"), "{why}");
        assert!(!why.contains("quits Norse Voice"), "{why}");
    }
}

#[test]
fn duck_is_described_as_the_fixed_dip_it_is() {
    let text = format!(
        "{} {}",
        Action::SoundboardDuck.name(),
        Action::SoundboardDuck.info().description
    );
    assert!(text.contains("12 dB"), "{text}");
    assert!(!text.contains("while speaking"), "{text}");
    let note = Action::SoundboardDuck.cli().unwrap().note.unwrap();
    assert!(note.contains("-12 dB"), "{note}");
}

#[test]
fn importing_can_refuse_keys_the_host_app_owns() {
    let km = Keymap::default();
    let toml = r#"
schema = 1
base = "norse-voice"
[[bind]]
action = "markers.add"
keys = ["Ctrl+S", "F9"]
"#;
    let plain = km.import_toml(toml).unwrap();
    assert!(plain.rejected_reserved.is_empty());
    let r = km
        .import_toml_with(toml, |_, c| {
            (c == KeyCombo::ctrl(Key::S)).then_some("Ctrl+S saves the profile.")
        })
        .unwrap();
    assert_eq!(r.rejected_reserved.len(), 1);
    assert_eq!(r.rejected_reserved[0].action, Action::MarkersAdd);
    assert_eq!(
        r.keymap.keys_for(Action::MarkersAdd),
        [KeyCombo::plain(Key::F9)]
    );
}

#[test]
fn the_pad_row_key_is_ctrl_b_in_the_studio_and_collides_with_nothing() {
    let a = Action::SoundboardPadRow;
    assert_eq!(a.id(), "soundboard.pad_row");
    assert_eq!(Action::from_id("soundboard.pad_row"), Some(a));
    assert_eq!(a.group(), ActionGroup::Soundboard);
    assert_eq!(a.states(), StateSet::STUDIO_ALWAYS);
    assert!(
        a.is_ui_only(),
        "the pad row is the window's own; no CLI, tray or MCP"
    );
    let ctrl_b = KeyCombo::ctrl(Key::B);
    assert!(is_reserved(ctrl_b).is_none());
    for preset in Preset::ALL {
        let km = Keymap::from_preset(preset);
        assert_eq!(km.keys_for(a), [ctrl_b], "{preset}");
        assert!(km.all_collisions().is_empty(), "{preset}");
        let others: Vec<Action> = Action::ALL
            .into_iter()
            .filter(|o| *o != a && km.keys_for(*o).contains(&ctrl_b))
            .collect();
        assert!(others.is_empty(), "{preset}: Ctrl+B is also {others:?}");
    }
}
