use futures_lite::future::block_on;
use moonbeam::assets::{AssetPath, get_asset};
use moonbeam::http::{Body, Response};
use std::{
	fs,
	path::{Path, PathBuf},
	sync::atomic::{AtomicU64, Ordering},
};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
	fn new() -> Self {
		let path = std::env::temp_dir().join(format!(
			"moonbeam-assets-test-{}-{}",
			std::process::id(),
			NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed)
		));
		let _ = fs::remove_dir_all(&path);
		fs::create_dir_all(&path).unwrap();
		Self(path)
	}

	fn path(&self) -> &Path {
		&self.0
	}
}

impl Drop for TempDir {
	fn drop(&mut self) {
		let _ = fs::remove_dir_all(&self.0);
	}
}

fn body_bytes(response: &Response<'_>) -> Vec<u8> {
	match response.body.as_ref() {
		Some(Body::Immediate(data)) => data.clone(),
		_ => panic!("expected an immediate body"),
	}
}

fn header_value<'a>(response: &'a Response<'_>, name: &str) -> Option<&'a str> {
	response
		.headers
		.iter()
		.find(|(header, _)| header.eq_ignore_ascii_case(name))
		.map(|(_, value)| value)
}

fn setup_assets() -> (TempDir, PathBuf) {
	let base = TempDir::new();
	let root = base.path().join("public");
	fs::create_dir_all(root.join("sub dir")).unwrap();
	fs::write(root.join("sub dir").join("hello world.txt"), b"hello world").unwrap();
	fs::write(base.path().join("secret.txt"), b"secret").unwrap();
	(base, root)
}

#[test]
fn get_asset_decodes_raw_path_segments_and_handles_etag() {
	let (_base, root) = setup_assets();

	let response = block_on(get_asset("/sub%20dir/hello%20world.txt", None, &root));
	assert_eq!(response.status, 200);
	assert_eq!(header_value(&response, "Content-Type"), Some("text/plain"));
	assert_eq!(body_bytes(&response), b"hello world".to_vec());

	let etag = header_value(&response, "ETag")
		.expect("response should include an ETag")
		.to_string();
	let response = block_on(get_asset(
		"/sub%20dir/hello%20world.txt",
		Some(etag.as_bytes()),
		&root,
	));
	assert_eq!(response.status, 304);
	assert_eq!(header_value(&response, "ETag"), Some(etag.as_str()));
}

#[test]
fn get_asset_rejects_unsafe_paths() {
	let (_base, root) = setup_assets();

	for path in [
		"/../secret.txt",
		"/%2e%2e/secret.txt",
		"/sub%20dir/../../secret.txt",
		"/sub%20dir/./hello%20world.txt",
		"/sub%20dir%2Fhello%20world.txt",
		"/sub%20dir%5Chello%20world.txt",
		"/sub%20dir/%00hello.txt",
	] {
		let response = block_on(get_asset(path, None, &root));
		assert_eq!(response.status, 404, "expected 404 for {path}");
	}
}

#[test]
fn asset_path_inspects_and_serves_validated_path() {
	let (_base, root) = setup_assets();

	let asset = AssetPath::decode("/sub%20dir/hello%20world.txt").unwrap();
	assert_eq!(
		asset.as_path(),
		Path::new("sub dir").join("hello world.txt").as_path()
	);

	let response = block_on(asset.clone().get_asset(None, &root));
	assert_eq!(response.status, 200);
	assert_eq!(body_bytes(&response), b"hello world".to_vec());

	assert!(AssetPath::decode("/%2e%2e/secret.txt").is_none());

	let response = block_on(get_asset("/missing.txt", None, &root));
	assert_eq!(response.status, 404);
}
