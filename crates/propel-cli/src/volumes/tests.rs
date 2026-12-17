use super::*;
use propel_core::daemon::fake;

fn plain() -> Style {
    Style::PLAIN
}

#[test]
fn ls_and_inspect_render_every_field() {
    assert_eq!(
        ls_lines(&[], plain(), false),
        ["No volumes. propel-engine spawn SNAPSHOT --volume NAME makes one."]
    );
    let mut a = fake::volume(1, Some("smp".into()), fake::SNAPSHOT_ID);
    a.generation = 3;
    a.instance = Some("ins_1".into());
    a.committed_snapshot = Some("snp_01JQA000000000000000000009".into());
    let mut b = fake::volume(2, None, fake::SNAPSHOT_ID);
    b.server = None;
    let lines = ls_lines(&[a.clone(), b.clone()], plain(), false);
    assert_eq!(
        lines[0].split_whitespace().collect::<Vec<_>>(),
        ["NAME", "SERVER", "GEN", "SIZE", "INSTANCE", "HIBERNATE"]
    );
    assert_eq!(
        lines[1].split_whitespace().collect::<Vec<_>>(),
        [
            "smp",
            "Paper",
            "26.3",
            "3",
            "8.0",
            "GiB",
            "ins_1",
            "snp_01JQA0000000"
        ]
    );
    assert!(lines[2].starts_with(&b.id), "{}", lines[2]);
    assert!(lines[2].contains(" – "), "{}", lines[2]);
    let v = ls_lines(&[a.clone()], plain(), true);
    assert!(v[0].starts_with("ID ") && v[0].ends_with("CREATED"), "{}", v[0]);
    assert!(
        v[1].contains(&a.id) && v[1].contains("snp_01JQA000000000000000000009"),
        "{}",
        v[1]
    );

    let i = inspect_lines(&a, plain());
    assert_eq!(i[0], format!("smp {}", a.id));
    for want in [
        "  generation  3",
        "  size        8.0 GiB",
        "  server      paper 26.3",
        "  instance    ins_1",
        "  lease       –",
        "  hibernate   snp_01JQA000000000000000000009",
    ] {
        assert!(i.contains(&want.to_owned()), "{want}: {i:?}");
    }
    assert!(i.iter().any(|l| l.contains(fake::SNAPSHOT_ID)));
    b.lease = Some(propel_proto::api::VolumeLease {
        instance: "ins_2".into(),
        since: "t".into(),
    });
    b.cloned_from = None;
    let i = inspect_lines(&b, plain());
    assert!(i.contains(&"  lease       ins_2 since t".to_owned()), "{i:?}");
    assert!(i.contains(&"  instance    –".to_owned()), "{i:?}");
    assert!(
        !i.iter().any(|l| l.contains("server") || l.contains("cloned")),
        "{i:?}"
    );
}
