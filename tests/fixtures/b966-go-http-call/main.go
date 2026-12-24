// B-966 の調査用（main へは入れない）: Go SDK の標準の形（要求の段で DispatchHttpCall し、コールバックで答える）。
package main

import (
	"github.com/proxy-wasm/proxy-wasm-go-sdk/proxywasm"
	"github.com/proxy-wasm/proxy-wasm-go-sdk/proxywasm/types"
)

func main() {}

func init() {
	proxywasm.SetVMContext(&vmContext{})
}

type vmContext struct{ types.DefaultVMContext }

func (*vmContext) NewPluginContext(uint32) types.PluginContext { return &pluginContext{} }

type pluginContext struct{ types.DefaultPluginContext }

func (*pluginContext) NewHttpContext(uint32) types.HttpContext { return &httpContext{} }

type httpContext struct{ types.DefaultHttpContext }

func (*httpContext) OnHttpRequestHeaders(int, bool) types.Action {
	headers := [][2]string{{":method", "GET"}, {":path", "/own"}, {":authority", "x"}}
	_, err := proxywasm.DispatchHttpCall("u", headers, nil, nil, 5000, func(int, int, int) {
		_ = proxywasm.SendHttpResponse(200, nil, []byte("answered by the callback"), -1)
	})
	if err != nil {
		proxywasm.LogCriticalf("dispatch failed: %v", err)
	}
	return types.ActionPause
}
