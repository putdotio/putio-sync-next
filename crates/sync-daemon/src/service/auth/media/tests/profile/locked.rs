use super::*;

struct RestorePermissions<'a> {
    directory: &'a File,
    original: &'a fs::Permissions,
}

impl Drop for RestorePermissions<'_> {
    fn drop(&mut self) {
        let _ = self.directory.set_permissions(self.original.clone());
    }
}

#[test]
fn locked_destination_preserves_original_and_retries_verified_replacement() -> io::Result<()> {
    let mut pair = Pair::prepare()?;
    let staged = pair.download(REQUEST, DATA, full(DATA))?;
    let original = pair.commit_download(REQUEST, DATA, staged, None)?;

    let request = "1123456789abcdef0123456789abcdef";
    let bytes = b"ABCDEFGH";
    pair.catalog.verify_bytes(FILE.get(), bytes)?;
    pair.begin("films", FILE, request)?;
    let Outcome::Staged(file) = pair.download(request, bytes, full(bytes))? else {
        panic!("expected completed replacement");
    };
    assert_ne!(file.identity, original.identity);
    let stage = pair.entry(file.identity)?.path();
    assert_eq!(
        pair.advance_request(request, Goal::Verify)?,
        Outcome::Verified(file)
    );

    let directory = File::open(pair.target.parent().unwrap())?;
    let permissions = directory.metadata()?.permissions();
    let result = {
        let _restore = RestorePermissions {
            directory: &directory,
            original: &permissions,
        };
        let mut locked = permissions.clone();
        locked.set_readonly(true);
        directory.set_permissions(locked)?;
        pair.advance_request(request, Goal::Commit)
    };
    assert_eq!(directory.metadata()?.permissions(), permissions);
    assert_eq!(
        result.unwrap_err().to_string(),
        "Restore write access to the folder."
    );
    pair.assert_target(Some((original, DATA)))?;
    assert_eq!(stage.metadata()?.ino(), file.identity);
    assert_eq!(fs::read(&stage)?, bytes);
    assert_eq!(
        pair.open()?.operation(7, request)?.outcome,
        Outcome::Verified(file)
    );
    assert_eq!(pair.download(request, bytes, [])?, Outcome::Verified(file));
    assert_eq!(
        pair.advance_request(request, Goal::Commit)?,
        Outcome::Committed(file)
    );
    assert!(!stage.try_exists()?);
    pair.assert_target(Some((file, bytes)))?;
    let profile = pair.open()?;
    assert_eq!(
        profile.operation(7, request)?.outcome,
        Outcome::Committed(file)
    );
    assert!(profile.plan(&pair.catalog, "films")?.is_empty());
    Ok(())
}
