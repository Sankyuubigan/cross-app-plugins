Hydra Channels Android — NOTICE / third-party licenses
======================================================

This module vendors or links against the following upstream components.
No GPL code from romanvht/ByeByeDPI is used; Kotlin glue is written in-house.

1. hufrea/byedpi (libbyedpi.so)
   License: MIT
   Copyright (c) hufrea and contributors
   Source: https://github.com/hufrea/byedpi
   Built from upstream sources in WSL/Linux CI; no modifications to engine
   logic beyond the build wrapper.

2. heiher/hev-socks5-tunnel (libhev-socks5-tunnel.so)
   License: MIT
   Copyright (c) heiher and contributors
   Source: https://github.com/heiher/hev-socks5-tunnel
   Upstream commit: c6e985795197a32c0371b266963b94b278811fd5
   Local patch: plugin-proxy-channels/android/native/hev-uid-drop.patch
     (per-flow UID-DROP: HevUidFilterCb + hev_socks5_tunnel_set_uid_filter(),
      called once per new TCP connection / UDP session, fail-closed).
   Build: plugin-proxy-channels/android/native/build-hev.sh
     (NDK 28.2.13676358, ndk-build, APP_ABI=arm64-v8a).

3. lwip (bundled by hev-socks5-tunnel)
   License: BSD-3-Clause
   Copyright (c) Swedish Institute of Computer Science
   Source: https://savannah.nongnu.org/projects/lwip/

4. mihomo (libmihomo.so, c-shared)
   License: GPL-3.0 (upstream)
   Source: https://github.com/MetaCubeX/mihomo
   Shipped as a separate shared library (c-shared, not gomobile; no
   libgojni.so). Include upstream LICENSE/NOTICE when distributing the APK.

5. Aether (optional, libaether.so + pt/)
   Evaluated separately for license/flags (API 29+, v2.4+/v2.5+); not included
   by default in this skeleton.

Build notes:
- All native engines MUST live in jniLibs/arm64-v8a/lib*.so (Android 10+ W^X).
- Never download/execve binaries from filesDir.
- minSdk = 29 (ConnectivityManager.getConnectionOwnerUid).
- Packaging: useLegacyPackaging = true and ABI slice check in android-build.cjs.
