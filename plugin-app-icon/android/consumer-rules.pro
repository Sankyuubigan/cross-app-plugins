# R8-keep для release-сборок хостов: AppIconHelper вызывается из Rust (JNI)
# по имени через ClassLoader.loadClass; R8 JNI-вызовы не видит и без keep
# вырезал бы класс из dex → ClassNotFoundException в рантайме.
-keep class org.appicon.** { *; }
