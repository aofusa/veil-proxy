// B-997: 公式の C++ SDK（proxy-wasm-cpp-sdk。Emscripten）で組む試験用の HTTP フィルタ。組み方は build.sh。
//
// Emscripten の組み立てが import する env の関数（emscripten_notify_memory_growth）と、SDK の API が import する
// ホスト関数（proxy_get_log_level・proxy_get_header_map_size・proxy_get_buffer_status）を通る。pthread_equal は、下の
// スレッドの ID の比べを書いても import に現れない（できたモジュールの import は 8 個で、pthread_equal は無い）。
#include <string>
#include <string_view>
#include <thread>

#include "proxy_wasm_intrinsics.h"

class FixtureRootContext : public RootContext {
public:
  explicit FixtureRootContext(uint32_t id, std::string_view root_id) : RootContext(id, root_id) {}

  bool onConfigure(size_t size) override {
    size_t length = 0;
    uint32_t flags = 1;
    if (getBufferStatus(WasmBufferType::PluginConfiguration, &length, &flags) != WasmResult::Ok ||
        length != size || flags != 0) {
      return false;
    }
    config = getBufferBytes(WasmBufferType::PluginConfiguration, 0, length)->toString();
    return true;
  }

  // どの登録が選ばれたかの印
  virtual const char *factory() const { return "default"; }

  std::string config;
};

class NamedRootContext : public FixtureRootContext {
public:
  explicit NamedRootContext(uint32_t id, std::string_view root_id) : FixtureRootContext(id, root_id) {}

  const char *factory() const override { return "named"; }
};

class FixtureContext : public Context {
public:
  explicit FixtureContext(uint32_t id, RootContext *root) : Context(id, root) {}

  FilterHeadersStatus onRequestHeaders(uint32_t, bool) override {
    // 初期のヒープ（64 KiB）を超える確保（メモリの伸長の通知を通る）
    const std::string big(2 << 20, 'a');
    auto *fixture = static_cast<FixtureRootContext *>(root());
    size_t header_bytes = 0;
    LogLevel level = LogLevel::critical;
    if (getRequestHeaderSize(&header_bytes) != WasmResult::Ok ||
        fixture->getLogLevel(&level) != WasmResult::Ok) {
      addRequestHeader("x-cpp-report", "host call failed");
      return FilterHeadersStatus::Continue;
    }
    const bool same_thread = std::this_thread::get_id() == std::thread::id(std::this_thread::get_id());
    // 上流へ送る要求のヘッダに書く（instance_reuse の無いモジュールは、段をまたいで context の状態が残らない）
    addRequestHeader("x-cpp-report",
                     "config=" + fixture->config + " big=" + std::to_string(big.size()) +
                         " last=" + std::string(1, big.back()) +
                         " header-bytes=" + std::to_string(header_bytes) +
                         " log-level=" + std::to_string(static_cast<int>(level)) +
                         " same-thread=" + std::to_string(same_thread) +
                         " factory=" + fixture->factory() +
                         " root-id=[" + std::string(fixture->root_id()) + "]");
    return FilterHeadersStatus::Continue;
  }

  FilterHeadersStatus onResponseHeaders(uint32_t, bool) override {
    addResponseHeader("x-cpp-config", static_cast<FixtureRootContext *>(root())->config);
    return FilterHeadersStatus::Continue;
  }
};

// SDK は plugin_root_id と同じ名前で登録したファクトリを引き、無ければ何もしない context を作る。名前を付けない登録
// （空の名前。Envoy の既定）と、"named" の登録の 2 つを持つ
static RegisterContextFactory register_FixtureContext(CONTEXT_FACTORY(FixtureContext),
                                                      ROOT_FACTORY(FixtureRootContext));
static RegisterContextFactory register_NamedContext(CONTEXT_FACTORY(FixtureContext),
                                                    ROOT_FACTORY(NamedRootContext), "named");
