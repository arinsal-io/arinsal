# Release packaging

On macOS, `tools/release/package.sh` uses the wx-enabled OTP 29.1.1 install
at `~/.cache/arinsal/otp-29.1.1-wx/lib/erlang`. Set `ARINSAL_OTP_ROOT` to
another wx-enabled OTP 29.1.1 root when packaging from a different
installation. The selected root must contain
`lib/wx-2.7/priv/wxe_driver.so` and an `observer-*` app.
`tools/release/build_otp_wx.sh` builds the OTP-29.1.1 source archive into that
fixed prefix and checks the installed wx and observer files.
The package bundles each OTP application's `ebin`, `priv`, and `include`
directories, including wx, observer, debugger, et, and their native libraries.
The ERTS C emulator is not included; Arinsal replaces it.

The wx driver keeps OTP's Homebrew wxWidgets runtime dependency. On this host,
`otool -L lib/wx-2.7/priv/wxe_driver.so` reports these wxWidgets dylibs:

```text
/opt/homebrew/opt/wxwidgets/lib/libwx_osx_cocoau_stc-3.2.dylib
/opt/homebrew/opt/wxwidgets/lib/libwx_osx_cocoau_xrc-3.2.dylib
/opt/homebrew/opt/wxwidgets/lib/libwx_osx_cocoau_html-3.2.dylib
/opt/homebrew/opt/wxwidgets/lib/libwx_baseu_xml-3.2.dylib
/opt/homebrew/opt/wxwidgets/lib/libwx_osx_cocoau_core-3.2.dylib
/opt/homebrew/opt/wxwidgets/lib/libwx_baseu-3.2.dylib
/opt/homebrew/opt/wxwidgets/lib/libwx_osx_cocoau_gl-3.2.dylib
/opt/homebrew/opt/wxwidgets/lib/libwx_osx_cocoau_aui-3.2.dylib
/opt/homebrew/opt/wxwidgets/lib/libwx_osx_cocoau_webview-3.2.dylib
```

The macOS host therefore needs Homebrew `wxwidgets` available at that prefix,
as well as the Cocoa, AppKit, and related system frameworks shown by
`otool -L`. The wx dylibs are not copied into the release archive.
