use gitcortex_store::usage::summarize_storage_roots;
use std::fs;

#[test]
fn includes_cache_without_double_counting_overlapping_roots() {
    for layout in [
        "separate",
        "equal",
        "nested-cache",
        "nested-data",
        "missing",
    ] {
        let root = tempfile::tempdir().unwrap();
        let (data, cache) = match layout {
            "equal" => (root.path().to_path_buf(), root.path().to_path_buf()),
            "nested-cache" => (root.path().to_path_buf(), root.path().join("cache")),
            "nested-data" => (root.path().join("data"), root.path().to_path_buf()),
            _ => (root.path().join("data"), root.path().join("cache")),
        };
        fs::create_dir_all(data.join("repo")).unwrap();
        fs::create_dir_all(data.join("models")).unwrap();
        fs::write(data.join("repo/graph.kuzu"), [0; 64]).unwrap();
        fs::write(data.join("models/legacy.bin"), [0; 32]).unwrap();
        if layout != "missing" {
            fs::create_dir_all(cache.join("models")).unwrap();
            fs::write(cache.join("models/weights.bin"), [0; 128]).unwrap();
        }
        let report = summarize_storage_roots(&data, &cache).unwrap();
        let model_bytes = if layout == "missing" { 32 } else { 160 };
        assert_eq!(report.total.apparent_bytes, 64 + model_bytes, "{layout}");
        assert_eq!(report.by_component["models"].apparent_bytes, model_bytes);
        assert_eq!(report.by_component["graph"].apparent_bytes, 64);
        assert_eq!(
            fs::read(data.join("models/legacy.bin")).unwrap(),
            vec![0; 32]
        );
        if layout == "missing" {
            assert!(!cache.exists());
        }
        let json = serde_json::to_string(&report).unwrap();
        assert!(!json.contains(root.path().to_str().unwrap()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let mut allocated = 0;
            for path in [
                data.join("repo/graph.kuzu"),
                data.join("models/legacy.bin"),
                cache.join("models/weights.bin"),
            ] {
                if let Ok(metadata) = fs::metadata(path) {
                    allocated += metadata.blocks() * 512;
                }
            }
            assert_eq!(report.total.allocated_bytes, allocated);
        }
    }
}
