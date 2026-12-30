use kithara_ui::{
    builtin, ids::SourceUri, render::Skin, shaping::FontPolicy, skin::parse_skin_over,
};

pub(super) fn skins() -> [Skin; 2] {
    [("red", "#ff0000"), ("blue", "#0000ff")].map(|(id, ink)| {
        let origin = SourceUri(format!("{id}.kskin.ron"));
        let patch = format!(
            r#"(schema:"kithara.skin",version:1,id:"{id}",custom:{{
                "two-axis":{{"ink":Color("{ink}")}},
                "two-axis-rect":{{"ink":Color("{ink}")}}
            }})"#
        );
        let doc = parse_skin_over(builtin::skin_doc(), &patch, &origin).expect("pair skin");
        Skin::resolve_with_font_policy(
            doc,
            builtin::text_doc(),
            &origin,
            &builtin::resolver(),
            FontPolicy::Embedded,
        )
        .expect("skin")
    })
}
