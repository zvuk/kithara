use kithara_test_utils::kithara;
use kithara_ui::{
    geom::{Pt, Rect},
    ids::SourceUri,
    layout::{Fit, GeometryError, Insets, Viewport, parse_layout},
    module::HitRegion,
};

#[kithara::test]
fn the_document_admits_a_contained_design() {
    let source = r#"(schema:"kithara.layout",version:1,id:"panel",
        viewport:(design_size:(200.0,100.0), fit:Contain, insets:(bottom:5.0)),
        root:Module(instance:"panel",source:"panel.kmodule.ron"))"#;
    let layout = parse_layout(source, &SourceUri("fixture:panel".into())).unwrap();
    let mut viewport = layout.viewport.unwrap();
    assert_eq!(
        viewport,
        Viewport::new(
            (200.0, 100.0),
            Fit::Contain,
            Insets::new(0.0, 0.0, 5.0, 0.0)
        )
    );
    let safe = Insets::new(20.0, 0.0, 10.0, 0.0);
    let keyboard = Insets::new(0.0, 0.0, 80.0, 0.0);
    let padded = viewport
        .resolve((1000, 800), 2.0, safe, keyboard)
        .unwrap()
        .unwrap();
    assert_eq!(padded.bounds().y, 42.5);
    viewport.insets = Insets::default();
    for dpi in [2, 4] {
        let scale = f64::from(dpi);
        let fit = viewport
            .resolve((500 * dpi, 400 * dpi), scale, safe, keyboard)
            .unwrap()
            .unwrap();
        assert_eq!(
            fit.bounds(),
            Rect {
                x: 0.0,
                y: 45.0,
                w: 500.0,
                h: 250.0
            }
        );
        assert_eq!(fit.transform().xx, 2.5);
        let point = Pt { x: 100.0, y: 50.0 };
        let at = fit.transform().apply(point);
        assert_eq!(at, Pt { x: 250.0, y: 170.0 });
        assert_eq!(fit.local(at), Some(point));
        assert_eq!(fit.local(Pt { x: 250.0, y: 30.0 }), None);
    }
    assert!(
        viewport
            .resolve((1000, 200), 2.0, safe, keyboard)
            .unwrap()
            .is_none()
    );
    for invalid in [0.0, -1.0, f64::INFINITY, f64::NAN] {
        assert!(matches!(
            viewport.resolve((1000, 800), invalid, safe, keyboard),
            Err(GeometryError {
                field: "device_scale",
                ..
            })
        ));
    }
    for invalid in [-1.0, f32::NAN, f32::INFINITY] {
        let bad = Insets::new(0.0, 0.0, invalid, 0.0);
        assert!(matches!(
            viewport.resolve((1000, 800), 2.0, safe, bad),
            Err(GeometryError {
                field: "keyboard.bottom",
                ..
            })
        ));
    }
}

#[kithara::test]
fn local_boundaries_and_path_winding_are_unambiguous() {
    let rect = HitRegion::Rect {
        x: 1.0,
        y: 2.0,
        w: 4.0,
        h: 5.0,
    };
    assert!(rect.contains(Pt { x: 1.0, y: 2.0 }));
    assert!(!rect.contains(Pt { x: 5.0, y: 2.0 }));
    assert!(!rect.contains(Pt { x: 1.0, y: 7.0 }));
    let disk = HitRegion::Disk {
        center: (0.0, 0.0),
        radius: 5.0,
    };
    assert!(disk.contains(Pt { x: 3.0, y: 4.0 }));
    let sector = HitRegion::AnnularSector {
        center: (0.0, 0.0),
        inner: 1.0,
        outer: 5.0,
        start: 270.0,
        end: 90.0,
    };
    assert!(sector.contains(Pt { x: 0.0, y: -1.0 }));
    assert!(sector.contains(Pt { x: 1.0, y: 0.0 }));
    assert!(!sector.contains(Pt { x: 0.0, y: 1.0 }));
    assert!(!sector.contains(Pt { x: 5.0, y: 0.0 }));
    for (rule, filled) in [("EvenOdd", false), ("NonZero", true)] {
        let source = format!(r#"Path(rule:{rule},data:"M0 0 H10 V10 H0 Z M2 2 H8 V8 H2 Z")"#);
        let path: HitRegion = ron::from_str(&source).unwrap();
        assert!(path.contains(Pt { x: 1.0, y: 1.0 }));
        assert_eq!(path.contains(Pt { x: 5.0, y: 5.0 }), filled);
        assert!(!path.contains(Pt { x: 11.0, y: 1.0 }));
        assert_eq!(
            ron::from_str::<HitRegion>(&ron::to_string(&path).unwrap()).unwrap(),
            path
        );
    }
}
