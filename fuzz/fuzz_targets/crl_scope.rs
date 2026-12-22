#![no_main]

//! 失効リストを選ぶための印（証明書・失効リストの DER、issuingDistributionPoint と CRL 配布点の突き合わせ）の読み取りの
//! ファジング（F-379）。panic せず、読み手どうしの結論が食い違わないことを検証する。

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    veil::fuzz_api::crl_scope_smoke(data);
});
