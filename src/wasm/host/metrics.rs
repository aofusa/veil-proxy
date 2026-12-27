//! Metrics Host Functions

use crate::wasm::exports::GuestMemory;
use wasmtime::{Caller, Linker};

use crate::wasm::constants::*;
use crate::wasm::context::HostState;

/// 1 つのインスタンスに定義できるメトリクスの数。値はインスタンスの寿命の間残るので、要求ごとに違う名前で定義し続ける
/// モジュールがホストのメモリを増やし続けないように、数と名前の大きさを限る
const MAX_METRICS: usize = 1024;

/// 名前の大きさの合計の上限（バイト）
const MAX_NAME_BYTES: usize = 256 * 1024;

/// ゲストが `proxy_define_metric` で定義したメトリクス（番号は 1 から）。root のもの: `on_configure` で定義した番号は
/// 要求の段でも使え、要求が終わっても値は残る
#[derive(Debug, Default)]
pub(crate) struct GuestMetrics {
    values: Vec<Value>,
    ids: std::collections::HashMap<(i32, String), i32>,
    name_bytes: usize,
}

#[derive(Debug, Clone, Copy)]
enum Value {
    Counter(i64),
    Gauge(i64),
    /// 記録した回数
    Histogram(i64),
}

impl GuestMetrics {
    /// 番号を返す（同じ名前と型なら同じ番号）。型が不正・上限を超えたら ABI の結果
    fn define(&mut self, metric_type: i32, name: String) -> Result<i32, i32> {
        let value = match metric_type {
            METRIC_TYPE_COUNTER => Value::Counter(0),
            METRIC_TYPE_GAUGE => Value::Gauge(0),
            METRIC_TYPE_HISTOGRAM => Value::Histogram(0),
            _ => return Err(PROXY_RESULT_BAD_ARGUMENT),
        };
        let key = (metric_type, name);
        if let Some(&id) = self.ids.get(&key) {
            return Ok(id);
        }
        let name_bytes = self.name_bytes + key.1.len();
        if self.values.len() >= MAX_METRICS || name_bytes > MAX_NAME_BYTES {
            return Err(PROXY_RESULT_INTERNAL_FAILURE);
        }
        self.name_bytes = name_bytes;
        self.values.push(value);
        let id = self.values.len() as i32;
        self.ids.insert(key, id);
        Ok(id)
    }

    fn get(&self, id: i32) -> Option<&Value> {
        self.values.get(usize::try_from(id).ok()?.checked_sub(1)?)
    }

    fn get_mut(&mut self, id: i32) -> Option<&mut Value> {
        self.values
            .get_mut(usize::try_from(id).ok()?.checked_sub(1)?)
    }
}

/// Helper to read string from WASM memory
fn read_string(caller: &mut Caller<'_, HostState>, ptr: i32, len: i32) -> Option<String> {
    let memory = caller.guest_memory()?;
    let data = memory.data(caller);

    let start = ptr as u32 as usize;
    let end = start + len as u32 as usize;

    if end > data.len() {
        return None;
    }

    String::from_utf8(data[start..end].to_vec()).ok()
}

/// Add metrics functions to linker
pub fn add_functions(linker: &mut Linker<HostState>) -> anyhow::Result<()> {
    // proxy_define_metric
    linker.func_wrap(
        "env",
        "proxy_define_metric",
        |mut caller: Caller<'_, HostState>,
         metric_type: i32,
         name_ptr: i32,
         name_size: i32,
         return_metric_id: i32|
         -> i32 {
            #[cfg(test)]
            crate::wasm::resident_tests::panic_in_metric();
            // Check capability
            {
                let state = caller.data();
                if !state.http_ctx.capabilities.allow_metrics {
                    return PROXY_RESULT_NOT_ALLOWED;
                }
            }

            // Read name
            let name = match read_string(&mut caller, name_ptr, name_size) {
                Some(n) => n,
                None => return PROXY_RESULT_INVALID_MEMORY_ACCESS,
            };

            let id = match caller.data_mut().metrics.define(metric_type, name) {
                Ok(id) => id,
                Err(result) => return result,
            };

            // Write metric ID
            let memory = match caller.guest_memory() {
                Some(mem) => mem,
                _ => return PROXY_RESULT_INVALID_MEMORY_ACCESS,
            };

            let data = memory.data_mut(&mut caller);
            let ptr = return_metric_id as u32 as usize;

            if ptr + 4 > data.len() {
                return PROXY_RESULT_INVALID_MEMORY_ACCESS;
            }

            data[ptr..ptr + 4].copy_from_slice(&id.to_le_bytes());

            PROXY_RESULT_OK
        },
    )?;

    // proxy_increment_metric
    linker.func_wrap(
        "env",
        "proxy_increment_metric",
        |mut caller: Caller<'_, HostState>, metric_id: i32, offset: i64| -> i32 {
            #[cfg(test)]
            crate::wasm::resident_tests::panic_in_metric();
            // Check capability
            {
                let state = caller.data();
                if !state.http_ctx.capabilities.allow_metrics {
                    return PROXY_RESULT_NOT_ALLOWED;
                }
            }

            let state = caller.data_mut();
            match state.metrics.get_mut(metric_id) {
                Some(Value::Counter(v) | Value::Gauge(v)) => *v = v.wrapping_add(offset),
                Some(Value::Histogram(_)) => return PROXY_RESULT_BAD_ARGUMENT,
                None => return PROXY_RESULT_NOT_FOUND,
            }

            PROXY_RESULT_OK
        },
    )?;

    // proxy_record_metric
    linker.func_wrap(
        "env",
        "proxy_record_metric",
        |mut caller: Caller<'_, HostState>, metric_id: i32, value: i64| -> i32 {
            // Check capability
            {
                let state = caller.data();
                if !state.http_ctx.capabilities.allow_metrics {
                    return PROXY_RESULT_NOT_ALLOWED;
                }
            }

            let state = caller.data_mut();
            match state.metrics.get_mut(metric_id) {
                Some(Value::Counter(v) | Value::Gauge(v)) => *v = value,
                Some(Value::Histogram(count)) => *count = count.wrapping_add(1),
                None => return PROXY_RESULT_NOT_FOUND,
            }

            PROXY_RESULT_OK
        },
    )?;

    // proxy_get_metric
    linker.func_wrap(
        "env",
        "proxy_get_metric",
        |mut caller: Caller<'_, HostState>, metric_id: i32, return_value: i32| -> i32 {
            // Check capability
            {
                let state = caller.data();
                if !state.http_ctx.capabilities.allow_metrics {
                    return PROXY_RESULT_NOT_ALLOWED;
                }
            }

            let state = caller.data();
            let value = match state.metrics.get(metric_id) {
                Some(Value::Counter(v) | Value::Gauge(v) | Value::Histogram(v)) => *v,
                None => return PROXY_RESULT_NOT_FOUND,
            };

            // Write value
            let memory = match caller.guest_memory() {
                Some(mem) => mem,
                _ => return PROXY_RESULT_INVALID_MEMORY_ACCESS,
            };

            let data = memory.data_mut(&mut caller);
            let ptr = return_value as u32 as usize;

            if ptr + 8 > data.len() {
                return PROXY_RESULT_INVALID_MEMORY_ACCESS;
            }

            data[ptr..ptr + 8].copy_from_slice(&value.to_le_bytes());

            PROXY_RESULT_OK
        },
    )?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 同じ名前と型は同じ番号で、値が続く。型が違えば別の番号（F-425）
    #[test]
    fn f425_the_same_metric_keeps_its_id() {
        let mut m = GuestMetrics::default();
        let define = |m: &mut GuestMetrics, t, n: &str| m.define(t, n.to_string());
        assert_eq!(define(&mut m, METRIC_TYPE_COUNTER, "a"), Ok(1));
        assert_eq!(define(&mut m, METRIC_TYPE_COUNTER, "b"), Ok(2));
        assert_eq!(define(&mut m, METRIC_TYPE_COUNTER, "a"), Ok(1));
        assert_eq!(define(&mut m, METRIC_TYPE_GAUGE, "a"), Ok(3));
        assert_eq!(define(&mut m, 9, "a"), Err(PROXY_RESULT_BAD_ARGUMENT));
        assert!(m.get(3).is_some());
        for id in [0, 4, -1, i32::MIN] {
            assert!(m.get(id).is_none(), "{id}");
        }
    }

    /// 数と名前の大きさの上限を超える定義は断り、定義済みのものは使える（F-425）
    #[test]
    fn f425_metric_definitions_are_limited() {
        let mut m = GuestMetrics::default();
        for i in 0..MAX_METRICS {
            assert_eq!(
                m.define(METRIC_TYPE_COUNTER, i.to_string()),
                Ok(i as i32 + 1)
            );
        }
        let over = m.define(METRIC_TYPE_COUNTER, "one more".to_string());
        assert_eq!(over, Err(PROXY_RESULT_INTERNAL_FAILURE));
        assert_eq!(m.define(METRIC_TYPE_COUNTER, "0".to_string()), Ok(1));

        let mut m = GuestMetrics::default();
        assert_eq!(
            m.define(METRIC_TYPE_COUNTER, "x".repeat(MAX_NAME_BYTES)),
            Ok(1)
        );
        let over = m.define(METRIC_TYPE_COUNTER, "y".to_string());
        assert_eq!(over, Err(PROXY_RESULT_INTERNAL_FAILURE));
    }
}
