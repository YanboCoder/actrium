use super::*;

#[test]
fn accepts_admin_origins_and_package_endpoints() {
    for address in [
        "https://packages.example",
        "https://packages.example/admin/api/packages",
        "http://127.0.0.1:8080",
    ] {
        let endpoint = upload_url(Url::parse(address).unwrap()).unwrap();
        assert_eq!(endpoint.path(), UPLOAD_PATH);
    }
}

#[test]
fn rejects_insecure_or_ambiguous_destinations() {
    for address in [
        "ssh://operator@packages.example/store",
        "http://packages.example",
        "https://operator@packages.example",
        "https://packages.example/other",
        "https://packages.example?token=unused",
    ] {
        assert!(
            upload_url(Url::parse(address).unwrap()).is_err(),
            "{address}"
        );
    }
}
