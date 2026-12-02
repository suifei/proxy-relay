# 本地构建（与 CI 产物等价的单文件二进制）
# 目标平台（本地）：当前平台
# 用法：make build | make clean
BIN ?= proxy-relay

ifeq ($(OS),Windows_NT)
BIN := proxy-relay.exe
endif

build:
	rustc -O -C strip=symbols proxy_relay.rs -o $(BIN)
clean:
	rm -f $(BIN) proxy-relay proxy-relay.exe proxy-relay-linux-* proxy-relay-macos-* proxy-relay-windows-*

.PHONY: build clean
