# R8-keep для release-сборок хостов (ProxyHydra/Hydra, King Orch).
#
# Классы пакета вызываются НЕ из Java/Kotlin приложения:
#  - ChannelsController — Rust (plugin-proxy-channels/crates) дергает его
#    методы через JNI (FindClass по полному имени); R8 JNI-вызовы не видит
#    и без keep вырезает класс из dex → ClassNotFoundException и мгновенный
#    краш приложения (инцидент 25.12.26, org.hydrachannels.app);
#  - ChannelsAidlClient + AIDL-стабы — используются внешними хостами
#    (King Orch) через signature-AIDL, из кода самого приложения не referenced;
#  - ChannelSession/ChannelsConfigStore — публичный контракт, который читает
#    ChannelsController; держим весь маленький self-contained пакет целиком.
-keep class org.proxychannels.** { *; }
