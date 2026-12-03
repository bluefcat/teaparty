use std::{fs, path::Path};
use teaparty::{
    imaging,
    model::{self, Settings, Tagger},
};

/// Run with a real checkpoint and a reference prediction generated on the same input.
#[test]
#[ignore = "requires TEAPARTY_REFERENCE_DIR and installed model weights"]
fn checkpoint_matches_reference() -> anyhow::Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let dir = tempfile::tempdir()?;
    let mut s = Settings::read(dir.path(), root)?;
    let fixture = std::path::PathBuf::from(
        std::env::var_os("TEAPARTY_REFERENCE_DIR").expect("reference image directory"),
    );
    let expected: Vec<String> = serde_json::from_slice(&fs::read(fixture.join("expected.json"))?)?;
    let input = model::input(
        &imaging::read_rgb(&fixture.join("model-sample.png"))?,
        s.input_size(),
    );
    for device in std::env::var("TEAPARTY_TEST_DEVICES")
        .unwrap_or_else(|_| "cpu".into())
        .split(',')
    {
        s.device = device.to_owned();
        let mut model = Tagger::load(&s, root)?;
        let result = model.predict(&[&input, &input], s.threshold)?;
        assert_eq!(result, vec![expected.clone(), expected.clone()], "{device}");
    }
    let tresnet = fixture.join("tresnet-test.ckpt");
    if tresnet.exists() {
        s.architecture = "tresnet_d".into();
        s.checkpoint = tresnet;
        s.device = "cpu".into();
        let expected: Vec<String> =
            serde_json::from_slice(&fs::read(fixture.join("tresnet-expected.json"))?)?;
        let input = model::input(&imaging::read_rgb(&fixture.join("model-sample.png"))?, 640);
        let mut model = Tagger::load(&s, root)?;
        assert_eq!(
            model.predict(&[&input, &input], s.threshold)?,
            vec![expected.clone(), expected]
        );
    }
    Ok(())
}
