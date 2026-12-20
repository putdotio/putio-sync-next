#[test]
fn file_ids_preserve_root_and_large_values() {
    use putio_sdk::FileId;

    assert_eq!(FileId::new(0), FileId::ROOT);
    let id = FileId::new(4_294_967_297);
    assert_ne!(id, FileId::new(1));
    assert_eq!(id.get(), 4_294_967_297);
}
