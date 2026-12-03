# DataWeb

DataWeb is an optional native module that provides `web.browser` to DataCode.
It is built on [RustBrowser](https://github.com/igornet0/RustBrowser), a
Servo-based browser, and it is **not** part of the DataCode build. DataCode
compiles and runs without it; only `from web import browser` needs it.

```
DataCode VM  ──native module ABI──▶  libdataweb  ──browser IPC──▶  rust-browser
             (dylib/dll/so)          (this crate)                  (Servo content process)
```

- `libdataweb` owns no browser engine. It talks to the `rust-browser`
  executable over RustBrowser's IPC protocol and translates DataCode opaque
  handles (`web_page`, `web_element`, `web_method`) into tab/element ids.
- DataCode never links DataWeb. The module is discovered at run time from a
  search path and attached as `web.browser`.
- Permissions are enforced by DataCode's VM through the ABI callback
  `VmContext::check_permission`; DataWeb cannot bypass `net.browser`.

## Requirements

| Component | Version / notes |
|-----------|-----------------|
| DataCode | ABI 1.15 or newer (module major must match, module minor ≤ VM minor) |
| Rust to build | 1.88 or newer (RustBrowser/Servo) |
| RustBrowser runtime | 0.1.5, commit `6c67b5ceba618dc371c579f05000fad13c907458` |
| Platforms | macOS Apple Silicon, macOS Intel, Linux x86_64, Linux ARM64, Windows x86_64 |

`rust-browser` is a **runtime dependency**: DataWeb starts it as a child
process. It is not embedded in the module.

## Build

From the DataCode repository root:

```sh
cargo build --manifest-path DataWeb/Cargo.toml --release
```

The module lands in `DataWeb/target/release/`:

| OS | File |
|----|------|
| macOS | `libdataweb.dylib` |
| Linux | `libdataweb.so` |
| Windows | `dataweb.dll` |

Build the runtime binary from RustBrowser at the pinned revision:

```sh
git clone https://github.com/igornet0/RustBrowser
cd RustBrowser
git checkout 6c67b5ceba618dc371c579f05000fad13c907458
cargo build -p browser-app --release
```

## Install

1. Put the module library in one of the directories DataCode searches:
   - the current working directory,
   - the directory of the DataCode executable,
   - `<exe dir>/native/`,
   - `~/.datacode/native/`,
   - any directory listed in `DATACODE_NATIVE_PATH` (path-list, same rules as
     `PATH`).
2. Put the `rust-browser` executable in one of:
   - the directory of the DataCode executable,
   - any directory in `PATH`,
   - `~/.datacode/dataweb/rust-browser` (`rust-browser.exe` on Windows),
   - or point `DATAWEB_BROWSER_BIN` at it.

Example (macOS/Linux):

```sh
mkdir -p ~/.datacode/native ~/.datacode/dataweb
cp DataWeb/target/release/libdataweb.dylib ~/.datacode/native/   # .so on Linux
cp RustBrowser/target/release/rust-browser ~/.datacode/dataweb/
```

Check that it works:

```sh
printf 'from web import browser\npage = browser.open("https://example.com")\nprint page.text()\npage.close()\n' > /tmp/dataweb-check.dc
datacode /tmp/dataweb-check.dc
```

## Update

Replace the module library and the `rust-browser` binary together. DataWeb
pins the RustBrowser IPC protocol/commit it was built against; a module built
for a different DataCode ABI major version is rejected by the VM at load time.

## Remove

Delete `libdataweb.*` / `dataweb.dll` and the `rust-browser` binary, then
clear `DATAWEB_BROWSER_BIN` / `DATAWEB_NATIVE_PATH` if you set them. DataCode
falls back to a build that has `web.http` and `web.data` only; importing
`browser` then fails with a missing-attribute error.

## Public API

The module exports, through the DataCode native-module ABI:

| Export | Purpose |
|--------|---------|
| `browser.open` | create a page (opaque `web_page`) |
| `native_plugin_call` | tag-routed dispatch for page/element/bound methods |
| `cleanup` | close every page and the browser session (idempotent) |

Opaque tags: 32 = `web_page`, 33 = `web_element`, 34 = `web_method`.

`web.browser` keeps the historical DataCode API:

```datacode
from web import browser

page = browser.open("https://example.com", headless=true, options={
    stealth: true,
    profile: "./profile"
})

page.goto("https://example.com/login")
page.type("#user", "admin")
page.fill("#pass", "secret")
page.click("button[type=submit]")
page.wait_for(".dashboard")
print(page.text())
print(page.html(".content"))
page.screenshot("./shot.png")

el = page.find(".item")
print(el.text())
print(el.attr("href"))
for item in page.find_all(".item") {
    print(item.text())
}

page.set_cookie("session", "abc")
print(page.cookies)
page.delete_cookie("session")
page.close()
```

## Tests

Run DataWeb unit tests:

```sh
cargo test --manifest-path DataWeb/Cargo.toml
```

End-to-end browser tests live in DataCode's `tests/web_browser_tests.rs`. They
are skipped unless both the module library and `rust-browser` are discoverable;
they use a local HTTP server and never touch the public internet.

## Current limitations

- The engine is Servo, not Chromium. Page layout/JS engine and anti-bot
  behaviour differ from Chrome; `stealth`, `user_agent`, `locale`, `timezone`
  and `headless` are accepted for API compatibility, but only `profile` and
  `viewport` currently change how the session is started.
- `screenshot` writes PNG bytes returned by RustBrowser (`capture_screenshot`).
- One browser session per thread; the module keeps it in a thread-local and
  closes it on `cleanup`, explicit `page.close()`, or program teardown.
- Localhost works because the content process is started without the
  automation-only private-network block; production URLs use the same path.
