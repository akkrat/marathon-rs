//! Port of vendor/vendor-apple/base/src/main/kotlin/com/malinskiy/marathon/apple/test/TestRequest.kt

use marathon_core::model::Test;
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XctrunLiteRequest {
    pub binary: String,
    pub socket: String,
    pub allure_out: Option<String>,
    pub reinstall_app: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TestRequest {
    pub workdir: String,
    pub remote_xctestrun: String,
    pub coverage: bool,
    pub tests: Option<Vec<Test>>,
    pub xcresult: Option<String>,
    /// Not a filter: `to_xcodebuild_test_filter` ignores it.
    pub test_target_name: Option<String>,
    /// Extra environment variables merged into `xcodebuild` / `xctrun_lite` execution (e.g. Tier-1 tuning).
    pub extra_env: BTreeMap<String, String>,
    /// Optional simulator destination architecture (`arch=arm64`) for `-destination`.
    pub destination_arch: Option<String>,
    /// Optional Tier-2 `xctrun_lite` execution parameters replacing `xcodebuild`.
    pub xctrun_lite: Option<XctrunLiteRequest>,
}
impl TestRequest {
    pub fn new(workdir: impl Into<String>, remote_xctestrun: impl Into<String>, coverage: bool) -> Self {
        Self {
            workdir: workdir.into(),
            remote_xctestrun: remote_xctestrun.into(),
            coverage,
            tests: None,
            xcresult: None,
            test_target_name: None,
            extra_env: BTreeMap::new(),
            destination_arch: None,
            xctrun_lite: None,
        }
    }
    /// One literal-quoted `-only-testing:` per test, in order and with duplicates.
    pub fn to_xcodebuild_test_filter(&self) -> Vec<String> {
        self.tests
            .iter()
            .flatten()
            .map(|test| format!("'-only-testing:{}'", test.to_test_name('/', '/').to_owned()))
            .collect()
    }
}

pub mod event;
pub use event::TestEvent;
