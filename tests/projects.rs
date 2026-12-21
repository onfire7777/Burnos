//! All folder changes use a fresh profile and disposable local folders.
mod common;
use burnos::{
    Result,
    desktop::{Desktop, Detached},
    harness::{Card, Harness, Reply, View},
};
use common::{ProfileDir, approval};
use std::{
    fs,
    time::{Duration, Instant},
};

fn open(dir: &ProfileDir) -> Result<Harness> {
    Harness::open(
        &dir.0,
        dir.0.join("absent"),
        None,
        Desktop::new(Detached, true),
    )
}

fn hear(h: &mut Harness, line: &str) -> Reply {
    let start = Instant::now();
    let mut r = h.hear(line);
    while h.busy() {
        if let Some(next) = h.poll() {
            r = next
        }
        assert!(
            start.elapsed() < Duration::from_secs(12),
            "Timeout during {line}"
        );
        std::thread::sleep(Duration::from_millis(1))
    }
    eprintln!("{} → {} ({:.1?})", line, r.text, start.elapsed());
    r
}

fn approve(h: &mut Harness, mut reply: Reply) -> Reply {
    for _ in 0..16 {
        assert_eq!(reply.card, Card::Approval, "{reply:?}");
        if reply.text.contains("Say confirm ") {
            return hear(h, &approval(&reply));
        }
        reply = hear(h, "Read more");
    }
    panic!("Unbounded project review")
}

#[test]
#[ignore = "requires BURNOS_MODELS"]
fn voice_changes_workspaces_and_preserves_separate_task_results() -> Result<()> {
    let dir = ProfileDir::fresh("voice-project")?;
    let mut h = open(&dir)?;
    let folder = h.workspace.join("Demo");
    fs::create_dir(&folder)?;
    fs::write(folder.join("one.txt"), "One")?;
    fs::write(folder.join("two.txt"), "Two")?;
    let mut say = common::spoken(hear)?;
    let r = say(&mut h, "Show project folders.")?;
    assert!(r.text.contains("Demo") && matches!(r.view, View::Folders(_)));
    let mut r = say(&mut h, "Use folder one.")?;
    assert!(r.text.contains("Demo") && r.card == Card::Approval);
    if r.text.contains("Say read more") {
        r = say(&mut h, "Read more.")?;
    }
    assert_eq!(say(&mut h, &approval(&r))?.card, Card::Project);
    assert_eq!(h.workspace, folder);
    let result = say(&mut h, "Start an agent to count the files.")?;
    assert!(result.text.contains("2 visible files"));
    let r = say(&mut h, "Use private workspace.")?;
    say(&mut h, &approval(&r))?;
    assert!(h.profile().jobs.is_empty());
    assert!(say(&mut h, "Recent projects.")?.text.contains("Demo"));
    let mut r = say(&mut h, "Use project one.")?;
    if r.text.contains("Say read more") {
        r = say(&mut h, "Read more.")?;
    }
    say(&mut h, &approval(&r))?;
    assert_eq!(h.workspace, folder);
    assert!(
        say(&mut h, "Read task one.")?
            .text
            .contains("2 visible files")
    );
    assert!(h.profile().history.is_empty());
    Ok(())
}

#[test]
fn project_selection_requires_a_fresh_review_and_reopens_privately() -> Result<()> {
    let dir = ProfileDir::fresh("projects")?;
    let mut h = open(&dir)?;
    let root = h.workspace.clone();
    let work = root.join("QA-Demo");
    fs::create_dir_all(work.join("sub"))?;
    fs::create_dir(root.join(".secret"))?;
    fs::write(work.join("flag.txt"), "Mercury")?;
    fs::write(root.join("flag.txt"), "Venus")?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(&root, root.join("Indirect"))?;
    assert!(
        hear(&mut h, "Start an agent to read file flag.txt")
            .text
            .contains("Venus")
    );
    assert!(hear(&mut h, "List files").text.contains("flag.txt"));
    let terminal = h.profile().current.unwrap();
    assert_eq!(hear(&mut h, "Use folder one").card, Card::Error);
    let page = hear(&mut h, "Browse current project");
    assert!(page.text.contains("QA-Demo"));
    assert!(!page.text.contains("secret") && !page.text.contains("Indirect"));
    assert!(hear(&mut h, "Open folder one").text.contains("sub"));
    let review = hear(&mut h, "Use this folder");
    assert_eq!(review.card, Card::Approval);
    hear(&mut h, "Cancel");
    assert_eq!(h.workspace, root);
    assert_eq!(hear(&mut h, "Use folder one").card, Card::Error);
    hear(&mut h, "Browse workspace");
    let review = hear(&mut h, "Use folder one");
    assert_eq!(approve(&mut h, review).card, Card::Project);
    assert_eq!(h.workspace, work);
    assert!(h.profile().jobs.is_empty() && h.profile().current.is_none());
    assert!(
        hear(&mut h, "Start an agent to read file flag.txt")
            .text
            .contains("Mercury")
    );
    assert_eq!(hear(&mut h, "Read task one").card, Card::Error);
    assert!(hear(&mut h, "List files").text.contains("flag.txt"));
    assert_ne!(h.profile().current, Some(terminal));
    let result = hear(&mut h, "Open folder sub");
    assert!(result.text.contains("sub"), "{result:?}");
    let preview = hear(&mut h, "Show Rust version");
    assert!(preview.text.contains("QA-Demo") && preview.text.contains("workspace/sub"));
    hear(&mut h, "Cancel");
    drop(h);
    let mut h = open(&dir)?;
    assert_eq!(h.workspace, root);
    assert_eq!(h.profile().current, Some(terminal));
    assert!(hear(&mut h, "Read task one").text.contains("Venus"));
    assert_eq!(hear(&mut h, "Read task two").card, Card::Error);
    assert_eq!(hear(&mut h, "Use project one").card, Card::Error);
    let preview = hear(&mut h, "Use project QA Demo");
    assert_eq!(approve(&mut h, preview).card, Card::Project);
    assert_eq!(h.workspace, work);
    assert!(hear(&mut h, "Read task two").text.contains("Mercury"));
    assert!(
        hear(&mut h, "Show Rust version")
            .text
            .contains("workspace/sub")
    );
    hear(&mut h, "Cancel");
    let close = hear(&mut h, "Close project");
    approve(&mut h, close);
    assert!(hear(&mut h, "Recent projects").text.contains("QA-Demo"));
    let forget = hear(&mut h, "Forget project one");
    assert_eq!(forget.card, Card::Approval);
    assert!(approve(&mut h, forget).text.contains("unchanged"));
    drop(h);
    let mut h = open(&dir)?;
    assert!(hear(&mut h, "Recent projects").text.contains("No other"));
    assert_eq!(fs::read_to_string(work.join("flag.txt"))?, "Mercury");
    assert!(!fs::read_to_string(dir.0.join("profile.json"))?.contains("Mercury"));
    Ok(())
}

#[test]
fn changed_folder_cannot_receive_grants_or_edits() -> Result<()> {
    let dir = ProfileDir::fresh("project-change")?;
    let mut h = open(&dir)?;
    let root = h.workspace.clone();
    let demo = root.join("Demo");
    fs::create_dir(&demo)?;
    hear(&mut h, "Show project folders");
    let grant = hear(&mut h, "Use folder one");
    assert_eq!(grant.card, Card::Approval);
    let first = root.join("First");
    fs::rename(&demo, &first)?;
    fs::create_dir(&demo)?;
    let r = approve(&mut h, grant);
    assert_eq!(r.card, Card::Error);
    assert!(r.text.contains("changed"));
    assert_eq!(h.workspace, root);
    hear(&mut h, "Show project folders");
    let grant = hear(&mut h, "Use folder one");
    assert_eq!(approve(&mut h, grant).card, Card::Project);
    assert_eq!(h.workspace, demo);
    let edit = hear(&mut h, "Write note sample saying Three blue birds");
    assert_eq!(edit.card, Card::Approval);
    let second = root.join("Second");
    fs::rename(&demo, &second)?;
    fs::create_dir(&demo)?;
    fs::write(demo.join("decoy.txt"), "not ours")?;
    let r = approve(&mut h, edit);
    assert!(r.text.contains("changed"), "{r:?}");
    for path in [&demo, &first, &second] {
        assert!(!path.join("sample.md").exists());
    }
    for line in [
        "List files",
        "Start an agent to read file decoy.txt",
        "Show project folders",
    ] {
        let r = hear(&mut h, line);
        assert!(
            r.text.contains("changed") && !r.text.contains("decoy"),
            "{r:?}"
        );
    }
    let back = hear(&mut h, "Use private workspace");
    assert_eq!(approve(&mut h, back).card, Card::Project);
    assert_eq!(h.workspace, root);
    assert_eq!(hear(&mut h, "Use project Demo").card, Card::Error);
    assert!(!fs::read_to_string(dir.0.join("profile.json"))?.contains("not ours"));
    Ok(())
}

#[test]
fn paged_folder_choices_require_a_visible_number() -> Result<()> {
    let dir = ProfileDir::fresh("project-pages")?;
    let mut h = open(&dir)?;
    let root = h.workspace.clone();
    for name in [
        "Alpha", "Beta", "Delta", "Ocean", "QA-Demo", "Zeta", ".hidden",
    ] {
        fs::create_dir(root.join(name))?;
    }
    fs::create_dir(root.join("QA-Demo/Nested"))?;
    let first = hear(&mut h, "Show folders");
    assert!(first.text.contains("1. Alpha") && !first.text.contains("Zeta"));
    assert_eq!(hear(&mut h, "Use folder five").card, Card::Error);
    let next = hear(&mut h, "More folders");
    assert!(next.text.contains("5. QA-Demo") && next.text.contains("6. Zeta"));
    assert_eq!(hear(&mut h, "Use folder one").card, Card::Error);
    assert!(hear(&mut h, "Open folder five").text.contains("Nested"));
    assert!(hear(&mut h, "Go up one folder").text.contains("Alpha"));
    let filtered = hear(&mut h, "Filter folders for QA Demo");
    assert!(filtered.text.contains("1. QA-Demo") && !filtered.text.contains("Alpha"));
    assert!(
        hear(&mut h, "Clear folder filter")
            .text
            .contains("1. Alpha")
    );
    hear(&mut h, "Cancel");
    assert_eq!(hear(&mut h, "Open folder one").card, Card::Error);
    assert_eq!(h.workspace, root);
    assert!(h.profile().history.is_empty());
    Ok(())
}

#[test]
fn plans_and_their_linked_results_are_scoped_to_the_selected_project() -> Result<()> {
    let dir = ProfileDir::fresh("plans")?;
    let mut h = open(&dir)?;
    let folder = h.workspace.join("Demo");
    fs::create_dir(&folder)?;
    fs::write(folder.join("sample.txt"), "sample")?;
    assert!(
        hear(&mut h, "Add to my plan Read the handbook")
            .text
            .contains("handbook")
    );
    hear(&mut h, "Show project folders");
    let r = hear(&mut h, "Use folder one");
    approve(&mut h, r);
    assert!(hear(&mut h, "Show my plan").text.contains("empty"));
    assert!(
        hear(&mut h, "Add to my plan Count files")
            .text
            .contains("Count files")
    );
    let r = hear(&mut h, "Work on item one");
    assert!(h.profile().jobs.is_empty());
    assert!(approve(&mut h, r).text.contains("1 visible file"));
    assert!(
        hear(&mut h, "Read item result one")
            .text
            .contains("1 visible file")
    );
    drop(h);
    let mut h = open(&dir)?;
    let r = hear(&mut h, "Show my plan");
    assert!(r.text.contains("handbook") && !r.text.contains("Count files"));
    assert_eq!(hear(&mut h, "Read result for item one").card, Card::Error);
    hear(&mut h, "Recent projects");
    let r = hear(&mut h, "Use project one");
    approve(&mut h, r);
    assert!(hear(&mut h, "Read item one").text.contains("Task 1"));
    assert!(
        hear(&mut h, "Read result for item one")
            .text
            .contains("1 visible file")
    );
    let r = hear(&mut h, "Use private workspace");
    approve(&mut h, r);
    hear(&mut h, "Recent projects");
    let r = hear(&mut h, "Forget project one");
    approve(&mut h, r);
    let profile = fs::read_to_string(dir.0.join("profile.json"))?;
    assert!(!profile.contains("Count files") && profile.contains("handbook"));
    Ok(())
}

#[test]
#[ignore = "requires BURNOS_MODELS"]
fn spoken_checklist_runs_one_reviewed_worker() -> Result<()> {
    let dir = ProfileDir::fresh("spoken-plan")?;
    let mut h = open(&dir)?;
    fs::write(h.workspace.join("a.txt"), "A")?;
    let mut say = common::spoken(hear)?;
    let r = say(&mut h, "Add to my plan count the files.")?;
    assert!(matches!(r.view, View::Plan { .. }), "{r:?}");
    let r = say(&mut h, "Work on item one.")?;
    assert!(h.profile().jobs.is_empty());
    let r = say(&mut h, &approval(&r))?;
    assert!(r.text.contains("1 visible file"), "{r:?}");
    let r = say(&mut h, "Read the result for item one.")?;
    assert!(r.text.contains("1 visible file"), "{r:?}");
    say(&mut h, "Complete item one.")?;
    assert!(say(&mut h, "Show my plan.")?.text.contains("Completed"));
    Ok(())
}
