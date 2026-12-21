//! The polkit policy: always an administrator's password, never remembered.

const POLICY: &str = include_str!("../../../packaging/files/no.norsesoftware.norse-voice.policy");

#[test]
fn the_policy_asks_for_an_administrator_every_time() {
    let tags = |t: &str| POLICY.matches(&format!("<{t}>auth_admin</{t}>")).count();
    for t in ["allow_any", "allow_inactive", "allow_active"] {
        assert_eq!(tags(t), 1, "{t}");
        assert_eq!(POLICY.matches(&format!("<{t}>")).count(), 1);
    }
    assert!(!POLICY.contains("keep") && !POLICY.contains("allow_gui"));
    assert_eq!(POLICY.matches("<action ").count(), 1);
    // `packaging/stage.sh` puts the real folder in.
    let path = "<annotate key=\"org.freedesktop.policykit.exec.path\">@HELPER_DIR@/norse-voice-update-helper</annotate>";
    assert!(POLICY.contains(path));
}
