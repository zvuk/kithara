use std::{collections::HashSet, panic::catch_unwind};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{CLASSES, Track, control_corpus, validate};

#[derive(Deserialize, Serialize)]
pub(super) struct Entry {
    pub(super) title: String,
    recording_id: String,
    listening_id: String,
    reference_id: String,
    enrichment: Option<Enrichment>,
}

#[derive(Deserialize, Serialize)]
struct Enrichment {
    artist: String,
    year: u16,
    vocals: Vec<String>,
    drums: Vec<String>,
}

pub(super) fn reconcile(legacy: &[String], tracks: &[Track]) -> Value {
    let mut recordings = HashSet::new();
    let mut artists = HashSet::new();
    let mut years = HashSet::new();
    let mut drums = HashSet::new();
    let mut vocals = HashSet::new();
    let mut additions = Vec::new();
    for track in tracks {
        let audit = &track.audit;
        for field in [
            &audit.title,
            &audit.recording_id,
            &audit.listening_id,
            &audit.reference_id,
        ] {
            assert!(!field.is_empty() && field.trim() == field.as_str());
        }
        assert!(recordings.insert(&audit.recording_id), "repeated recording");
        if !CLASSES.contains(&track.class.as_str()) {
            assert!(audit.enrichment.is_none());
            continue;
        }
        let pop = audit.enrichment.as_ref().expect("Russian Pop metadata");
        assert!(!pop.artist.trim().is_empty() && pop.year > 0);
        artists.insert(pop.artist.trim());
        years.insert(pop.year);
        for vocal in &pop.vocals {
            assert!(matches!(vocal.as_str(), "female" | "male"));
            vocals.insert(vocal);
        }
        for drum in &pop.drums {
            assert!(matches!(drum.as_str(), "live" | "programmed"));
            drums.insert(drum);
        }
        if matches!(track.class.as_str(), "backbeat" | "halftime") {
            assert!(!track.reference.backbeats_s.is_empty());
        }
        additions.push(track);
    }
    assert!(artists.len() > 1 && years.len() > 1);
    assert_eq!(drums.len(), 2);
    assert_eq!(vocals.len(), 2);
    let mut rows = Vec::new();
    let mut techno = 0;
    for (index, original) in legacy.iter().enumerate() {
        let track = tracks
            .iter()
            .find(|t| &t.id == original)
            .expect("legacy track");
        if track.class == "techno" {
            techno += 1;
        }
        let mut row = json!(track);
        row["position"] = json!(index + 1);
        rows.push(row);
    }
    assert!(techno > 0 && techno < rows.len());
    json!({
        "techno_count":techno, "legacy_pop_count":rows.len()-techno,
        "legacy":rows, "additions":additions
    })
}

pub(super) fn control(id: &str, class: &str, split: &str) -> Entry {
    let held = split == "heldout";
    Entry {
        title: format!("Control {id}"),
        recording_id: id.into(),
        listening_id: format!("listening-{id}"),
        reference_id: format!("human-{id}"),
        enrichment: CLASSES.contains(&class).then(|| Enrichment {
            artist: format!("Artist {id}"),
            year: if held { 2000 } else { 2020 },
            vocals: vec![if held { "female" } else { "male" }.into()],
            drums: vec![if held { "live" } else { "programmed" }.into()],
        }),
    }
}

#[kithara::test]
fn curation_requires_receipts_diversity_and_distinct_recordings() {
    let rejects = |change: fn(&mut [Track])| {
        let mut manifest = control_corpus();
        change(&mut manifest.tracks);
        assert!(catch_unwind(|| validate(&manifest)).is_err());
    };
    rejects(|tracks| tracks[0].audit.listening_id.clear());
    rejects(|tracks| tracks[0].audit.reference_id = " ".into());
    rejects(|tracks| tracks[1].audit.recording_id = tracks[0].audit.recording_id.clone());
    rejects(|tracks| {
        tracks
            .iter_mut()
            .find(|t| t.class == "backbeat")
            .expect("backbeat")
            .reference
            .backbeats_s
            .clear();
    });
    rejects(|tracks| {
        tracks
            .iter_mut()
            .find(|t| t.audit.enrichment.is_some())
            .expect("addition")
            .audit
            .enrichment = None;
    });
    rejects(|tracks| {
        let addition = tracks
            .iter_mut()
            .find(|t| t.audit.enrichment.is_some())
            .expect("addition");
        addition.id.insert(0, '0');
    });
    rejects(|tracks| {
        for pop in tracks
            .iter_mut()
            .filter_map(|t| t.audit.enrichment.as_mut())
        {
            pop.drums = vec!["programmed".into()];
        }
    });
    rejects(|tracks| {
        for pop in tracks
            .iter_mut()
            .filter_map(|t| t.audit.enrichment.as_mut())
        {
            pop.vocals = vec!["male".into()];
        }
    });
}
