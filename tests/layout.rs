use agent_surface::layout::{commands, Layout, Panel, Slot};
use agent_surface::watch::{Change, Watched};

fn panels() -> Vec<Panel> {
    vec![
        Panel::new("files", "The file list.", &["center"]).always_shown(),
        Panel::new("places", "Pinned folders.", &["left", "right"]).sized(100.0, 200.0, 300.0),
        Panel::new("preview", "The selected file.", &["right", "left"]).sized(200.0, 300.0, 600.0).starts_hidden(),
    ]
}

fn order(l: &Layout, r: &str) -> Vec<String> {
    l.regions.get(r).into_iter().flatten().map(|s| s.panel.clone()).collect()
}

#[test]
fn panels_move_hide_and_resize_within_their_rules() {
    let p = panels();
    let mut l = Layout::new(&p);
    assert_eq!(l.shown("right").len(), 0, "starts hidden");
    l.move_to(&p, "preview", "left", 0).unwrap();
    assert_eq!(order(&l, "left"), ["preview", "places"]);
    l.move_to(&p, "preview", "left", 99).unwrap();
    assert_eq!(order(&l, "left"), ["places", "preview"]);
    // Hidden panels don't count: 0 is before the first one that shows.
    let mut h = Layout::new(&p);
    h.move_to(&p, "places", "right", 0).unwrap();
    assert_eq!(order(&h, "right"), ["preview", "places"]);
    assert_eq!(l.move_to(&p, "files", "left", 0).unwrap_err().code, "wrong_region");
    assert_eq!(l.move_to(&p, "nope", "left", 0).unwrap_err().code, "unknown_panel");
    assert_eq!(l.set_hidden(&p, "files", true).unwrap_err().code, "always_shown");
    l.set_hidden(&p, "preview", false).unwrap();
    assert_eq!(l.shown("left").len(), 2);
    l.resize(&p, "places", 9999.0).unwrap();
    assert_eq!(l.slot("places").unwrap().size, Some(300.0));
    assert_eq!(l.resize(&p, "files", 10.0).unwrap_err().code, "no_size");
}

#[test]
fn any_file_becomes_a_usable_layout() {
    let p = panels();
    let slot = |n: &str, hidden, size| Slot { panel: n.into(), hidden, size };
    let mut l = Layout::default();
    l.regions.insert("left".into(), vec![slot("gone", false, None), slot("files", true, None), slot("places", false, Some(f32::NAN)), slot("places", false, None)]);
    l.regions.insert("center".into(), vec![slot("files", true, None)]);
    l.regions.insert("ceiling".into(), vec![slot("preview", false, None)]);
    assert_eq!(l.normalize(&p).len(), 4, "gone, files, places twice, preview on the ceiling");
    assert_eq!((order(&l, "left"), order(&l, "center"), order(&l, "right")), (vec!["places".into()], vec!["files".into()], vec!["preview".into()]));
    assert_eq!(l.slot("places").unwrap().size, Some(200.0));
    assert!(!l.slot("files").unwrap().hidden, "it can't be hidden");
    assert!(!l.regions.contains_key("ceiling"));
    let again = l.clone();
    assert!(l.normalize(&p).is_empty());
    assert_eq!(l, again);
}

#[test]
fn layout_commands_are_complete() {
    let s = agent_surface::Surface::builder("x", "1", "An app.").commands(commands(&panels())).build();
    assert_eq!(agent_surface::conform::check(s.manifest()), Vec::<String>::new());
}

#[test]
fn edits_to_the_file_show_up_and_broken_ones_do_no_harm() {
    let d = std::env::temp_dir().join(format!("agent-surface-watch-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    let f = d.join("layout.toml");
    let _ = std::fs::remove_file(&f);
    let p = panels();
    let (mut w, c) = Watched::open(&f, Layout::new(&p));
    assert_eq!(c, Change::None);
    w.save().unwrap();
    assert_eq!(w.look(), Change::None, "our own write isn't news");
    let text = std::fs::read_to_string(&f).unwrap();
    std::fs::write(&f, text.replace("200.0", "250.0")).unwrap();
    // Someone else's edit is never overwritten.
    assert!(w.save().is_err());
    assert_eq!(w.look(), Change::Loaded);
    assert_eq!(w.value.slot("places").unwrap().size, Some(250.0));
    // Unreadable for a moment (here: a folder in its place): that passes.
    let aside = d.join("aside");
    std::fs::rename(&f, &aside).unwrap();
    std::fs::create_dir(&f).unwrap();
    assert!(matches!(w.look(), Change::Broken(_)));
    assert!(w.save().is_err());
    std::fs::remove_dir(&f).unwrap();
    std::fs::rename(&aside, &f).unwrap();
    assert_eq!(w.look(), Change::None);
    w.save().unwrap();
    std::fs::write(&f, "[[[").unwrap();
    assert!(matches!(w.look(), Change::Broken(_)));
    assert_eq!(w.value.slot("places").unwrap().size, Some(250.0));
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "[[[");
    assert_eq!(w.look(), Change::None, "said once");
    // The person's edit with a mistake in it isn't overwritten either.
    assert!(w.save().is_err());
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "[[[");
    // A misspelled name is a mistake, not an empty layout.
    std::fs::write(&f, text.replace("regions", "regoins")).unwrap();
    assert!(matches!(w.look(), Change::Broken(_)));
    for bad in [&b""[..], &[0xff, 0xfe]] {
        std::fs::write(&f, bad).unwrap();
        assert!(matches!(w.look(), Change::Broken(_)));
        assert_eq!(w.look(), Change::None);
        assert!(w.save().is_err());
    }
    w.overwrite().unwrap();
    assert!(w.broken().is_none());
    w.save().unwrap();
    let _ = std::fs::remove_dir_all(&d);
}
