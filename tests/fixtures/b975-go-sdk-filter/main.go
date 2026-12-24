// 試験用のフィルタ（B-975）: 公式の Go（GOOS=wasip1）と Go の SDK をそのまま使う。組み立ては
// `tests/standalone/b975_go_sdk_tests.rs`。要求ヘッダ `x-mode` で、要求の段ですることを選ぶ。
package main

import (
	"fmt"
	"os"
	"runtime"
	"time"

	"github.com/proxy-wasm/proxy-wasm-go-sdk/proxywasm"
	"github.com/proxy-wasm/proxy-wasm-go-sdk/proxywasm/types"
)

func main() {}

func init() {
	proxywasm.SetVMContext(&vmContext{})
}

type vmContext struct{ types.DefaultVMContext }

func (*vmContext) NewPluginContext(uint32) types.PluginContext { return &pluginContext{} }

type pluginContext struct {
	types.DefaultPluginContext
	config string
}

// 設定を読む。`reject` なら断る
func (p *pluginContext) OnPluginStart(int) types.OnPluginStartStatus {
	config, err := proxywasm.GetPluginConfiguration()
	if err != nil {
		proxywasm.LogCriticalf("no configuration: %v", err)
		return types.OnPluginStartStatusFailed
	}
	p.config = string(config)
	if p.config == "reject" {
		return types.OnPluginStartStatusFailed
	}
	return types.OnPluginStartStatusOK
}

func (p *pluginContext) NewHttpContext(uint32) types.HttpContext {
	return &httpContext{plugin: p}
}

type httpContext struct {
	types.DefaultHttpContext
	plugin *pluginContext
}

func (h *httpContext) reply(body string) {
	headers := [][2]string{{"x-go-config", h.plugin.config}}
	if err := proxywasm.SendHttpResponse(201, headers, []byte(body), -1); err != nil {
		proxywasm.LogCriticalf("cannot reply: %v", err)
	}
}

// 上流 `u` へ `/own` を出し、応答のコールバックで `done` を呼ぶ（要求は止める）
func call(done func(body string)) types.Action {
	headers := [][2]string{{":method", "GET"}, {":path", "/own"}, {":authority", "x"}}
	_, err := proxywasm.DispatchHttpCall("u", headers, nil, nil, 10000, func(_, size, _ int) {
		body, err := proxywasm.GetHttpCallResponseBody(0, size)
		if err != nil {
			proxywasm.LogCriticalf("no response body: %v", err)
		}
		done(string(body))
	})
	if err != nil {
		proxywasm.LogCriticalf("dispatch failed: %v", err)
		return types.ActionContinue
	}
	return types.ActionPause
}

func (h *httpContext) OnHttpRequestHeaders(int, bool) types.Action {
	mode, _ := proxywasm.GetHttpRequestHeader("x-mode")
	switch mode {
	case "call-reply":
		return call(func(body string) { h.reply("answered by the callback: " + body) })
	case "call-resume":
		return call(func(string) { _ = proxywasm.ResumeHttpRequest() })
	case "gc":
		// ごみ集めとゴルーチンの受け渡しは、sched_yield・poll_oneoff・時計を使う
		done := make(chan int)
		go func() {
			runtime.GC()
			done <- 42
		}()
		h.reply(fmt.Sprintf("goroutine %d", <-done))
	case "empty":
		// 空の値（B-1014）。ホストが確保関数を大きさ 0 で呼ぶと、SDK の確保関数は panic する
		header, herr := proxywasm.GetHttpRequestHeader("x-empty")
		query, qerr := proxywasm.GetProperty([]string{"request", "query"})
		rootID, rerr := proxywasm.GetProperty([]string{"plugin_root_id"})
		serr := proxywasm.SetSharedData("b1014", nil, 0)
		shared, _, gerr := proxywasm.GetSharedData("b1014")
		h.reply(fmt.Sprintf("header=%q %v query=%q %v root_id=%q %v shared=%q %v %v",
			header, herr, query, qerr, rootID, rerr, shared, serr, gerr))
	case "stdio":
		fmt.Println("b975 stdout")
		fmt.Fprintln(os.Stderr, "b975 stderr")
		_, file := os.ReadFile("/etc/passwd")
		h.reply(fmt.Sprintf("args=%d env=%d file=%v", len(os.Args), len(os.Environ()), file != nil))
	case "sleep-short":
		started := time.Now()
		time.Sleep(10 * time.Millisecond)
		h.reply(fmt.Sprintf("slept %v", time.Since(started) >= 10*time.Millisecond))
	case "sleep-long":
		time.Sleep(time.Hour)
		h.reply("woke up")
	default:
		return types.ActionContinue
	}
	return types.ActionPause
}

func (h *httpContext) OnHttpResponseHeaders(int, bool) types.Action {
	_ = proxywasm.ReplaceHttpResponseHeader("x-go-config", h.plugin.config)
	return types.ActionContinue
}
