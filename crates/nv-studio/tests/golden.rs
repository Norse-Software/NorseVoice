//! Golden files: the rendered drop-in and plans must match `tests/golden/` byte for byte.
//! After an intended change, run the tests once with `NV_STUDIO_BLESS=1` and review the diff.

use nv_studio::*;
use std::path::{Path, PathBuf};

fn golden(name: &str, actual: &str) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name);
    if std::env::var_os("NV_STUDIO_BLESS").is_some() {
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e} (run with NV_STUDIO_BLESS=1)", path.display()));
    assert!(
        want == actual,
        "{name} differs from the golden file; run with NV_STUDIO_BLESS=1 and review the diff\n\
         --- actual ---\n{actual}"
    );
}

#[test]
fn default_studio_dropin() {
    let s = StudioConfig::default_studio();
    let text = render_dropin(&s).unwrap();
    assert_eq!(text, render_dropin(&s).unwrap(), "not deterministic");
    golden("default.conf", &text);
}

#[test]
fn default_studio_plan() {
    golden(
        "default.plan.txt",
        &plan(&StudioConfig::default_studio()).unwrap().render(),
    );
}

#[test]
fn software_mic_studio() {
    let s = StudioConfig::default_studio_software_mic();
    golden("software-mic.conf", &render_dropin(&s).unwrap());
    golden("software-mic.plan.txt", &plan(&s).unwrap().render());
}

#[test]
fn remove_plans() {
    let file = Path::new("$XDG_CONFIG_HOME/pipewire/pipewire.conf.d").join(DROPIN_FILE);
    let ours = render_dropin(&StudioConfig::default_studio()).unwrap();
    let mut all = String::new();
    for current in [Some(ours.as_str()), None, Some("context.modules = []\n")] {
        all.push_str(&remove_plan(&file, current).render());
        all.push_str("---\n");
    }
    golden("remove.txt", &all);
}
