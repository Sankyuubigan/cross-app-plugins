# plugin-proxy-channels — Android module (skeleton)

Status: **Kotlin/AIDL compile green** (`./gradlew.bat compileDebugKotlin`, minSdk 29); native `.so`/JNI built and packaged in `jniLibs/arm64-v8a` (libmihomo.so, libhev-socks5-tunnel.so, libbyedpi.so, libproxy_jni.so).

## Layout
- `src/main/AndroidManifest.xml` — `ChannelsForegroundService` (Proxy-only),
  `ProxyVpnService` (VPN allowlist/DROP/protect), `ChannelsAidlService`
  (`protectionLevel="signature"`, единственный exported компонент),
  `CleanModeTileService` (QS Tile «Чистый режим»), `BootReceiver`.
- `src/main/aidl/org/proxychannels/IChannelsAidlService.aidl` — `getSessionJson()` (интерфейс `IChannelsAidlService`, сервис `.ChannelsAidlService`).
- `src/main/kotlin/org/proxychannels/` — Kotlin glue (без GPL-кода ByeByeDPI).
- `NOTICE.md` — MIT/BSD уведомления (`byedpi`, `hev-socks5-tunnel`, `lwip`).
- `ChannelsAidlClient.kt` — клиент signature-AIDL (`servicePackage` = пакет приложения-сервиса, не хоста; есть suspend и `querySessionBlocking`).
- `ChannelsController.kt` — публичный вход для хоста: `startProxyOnly(ctx, channel, yaml)`, `stopProxyOnly`, `startVpn(ctx, allowedPackages)` (fail-closed), `stopVpn`, `queryExternalSession(ctx, proxyHydraPackage)`.
- `ChannelsConfigStore.kt` — атомарная запись `filesDir/proxy/mihomo.yaml`.
- `ProxyVpnService` — fail-closed allowlist (пустой список = отказ от TUN), UID-фильтр через `getConnectionOwnerUid`, `protect(fd)` через JNI.

## Security contract (спец §3.3)
1. **Proxy-only (основной режим):** случайный loopback порт + CSPRNG auth на
   сессию, без `VpnService` (нет `TRANSPORT_VPN`/`tun0`).
2. **VPN-режим:** allowlist через `addAllowedApplication`, UID-фильтр
   (`getConnectionOwnerUid`) с DROP для чужих/INVALID_UID, `protect(fd)` для
   всех outbound-сокетов, пересборка TUN по `NetworkCallback`, `onRevoke`.
3. **AIDL:** `org.proxychannels.permission.BIND_CHANNELS` signature — чужой
   debug-сертификат получает `SecurityException`. Пароль сессии не логируется.
4. **W^X:** только `jniLibs/arm64-v8a/lib*.so`, без exec из filesDir.

## Native build (WSL/Linux CI)
- `libbyedpi.so` — `hufrea/byedpi` (MIT), `libhev-socks5-tunnel.so` —
  `heiher/hev-socks5-tunnel` (MIT, bundled lwip BSD-3-Clause).
- `libmihomo.so` — mihomo c-shared (не gomobile).
- `libproxy_jni.so` — наш JNI-мост (`ProxyNative`) к движкам; `useLegacyPackaging = true`.
- ABI slice must be checked fail-closed in `android-build.cjs` (как в King Orch).

## Known gaps
- `ProxyNative` реализован в `crates/android-jni` (JNI); .so собраны для arm64-v8a.
- `allowed_packages` (CSV в `SharedPreferences("proxy_channels")`) должен заполнять хост; `allowedUids` резолвится из PackageManager.
- VPN `rebuildTun` пересоздаёт TUN и перезапускает hev-туннель (mihomo proxy-only остаётся жив).
- UID-DROP в hev-пути: ядро VpnService уже ограничивает TUN allowlist-ом (`addAllowedApplication`); `isUidAllowed`/`getConnectionOwnerUid` пока не вызывается из нативного per-packet цикла hev (нужен хук в lwip/hev).
- Хост обязан положить активный mihomo YAML в `filesDir/proxy/mihomo.yaml` (или передать `config_path` в `EXTRA_CONFIG`); у ProxyHydra Android пока нет UI импорта профилей каналов.
- Мобильный фасад готов и встроен: `src/android.rs` (JNI-мост) + `mobile_gateway_session` в `src/lib.rs` (прецедент: ProxyHydra signature-AIDL → своя proxy-only сессия → старт своей). Gateway-хост (King Orch) подключает его через `plugin_cloud_routers::mobile::set_local_proxy_resolver` — слот `hydra-combo` в `gateway.json` обновляется перед стартом embedded-шлюза (`prepare_local_proxy`).
