//! The import dialog, as tests go through it: a file set ahead, each step's button, what's
//! shown and picked.

use std::path::{Path, PathBuf};

use egui::Role;
use egui_kittest::kittest::{NodeT, Queryable};

use super::*;

/// A file in the fixture's folder.
pub fn file(fx: &Fixture, name: &str, bytes: &[u8]) -> PathBuf {
    let path = fx.dir.path().join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

/// Right-clicks a table, picks Import into…, with `path` as the file.
pub fn import_into(app: &mut WorkspaceApp, table: &str, path: &Path) {
    app.state_mut().workspace.as_mut().unwrap().import_next_from(path.to_owned());
    app.get_by_role_and_label(Role::ListBoxOption, table).click_secondary();
    app.run_ok();
    app.get_by_label("Import into…").click();
    app.run_ok();
    wait_for(app, "1 · The file");
}

pub fn button_enabled(app: &WorkspaceApp, label: &str) -> bool {
    !app.get_by_role_and_label(Role::Button, label).accesskit_node().is_disabled()
}

pub fn shows(app: &WorkspaceApp, text: &str) -> bool {
    app.query_all_by_label_contains(text).next().is_some()
}

/// Next, once it can be pressed. `checked` passes at once if the checks
/// haven't started yet, so on a slow machine Next was clicked while still
/// greyed out and nothing happened (found 2026-11-11, 1 run in 40 here; failed
/// on CI's Windows 2026-12-18).
pub fn next(app: &mut WorkspaceApp) {
    wait_until(app, "Next to be ready", |a| button_enabled(a, "Next"));
    app.get_by_role_and_label(Role::Button, "Next").click();
    app.run_ok();
}

/// Picks an option in a dropdown.
pub fn choose_in(app: &mut WorkspaceApp, dropdown: &str, option: &str) {
    app.get_by_role_and_label(Role::ComboBox, dropdown).click();
    app.run_ok();
    let node = app
        .query_all_by_label(option)
        .rfind(|n| n.accesskit_node().role() == Role::Button)
        .unwrap_or_else(|| panic!("no option {option}"));
    node.click();
    app.run_ok();
}

/// Waits for the table's structure, and every row to be checked.
pub fn checked(app: &mut WorkspaceApp) {
    wait_until(app, "the checks", |a| !shows(a, "Checking") && !shows(a, "Reading"));
}
