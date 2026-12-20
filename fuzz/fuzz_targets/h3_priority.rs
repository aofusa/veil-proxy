#![no_main]

//! HTTP/3 の要求の優先度（RFC 9218 の `priority` ヘッダ・PRIORITY_UPDATE の値）の読み取りのファジング（F-360）。
//! panic せず、結果が urgency 0〜7 と incremental の印に収まることを検証する。

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    veil::fuzz_api::h3_priority_smoke(data);
});
