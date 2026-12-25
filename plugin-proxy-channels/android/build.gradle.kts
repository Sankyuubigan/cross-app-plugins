plugins {
    id("com.android.library")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "org.proxychannels"
    compileSdk = 36
    defaultConfig {
        minSdk = 29
        consumerProguardFiles("consumer-rules.pro")
        ndk { abiFilters += "arm64-v8a" }
    }
    packaging {
        jniLibs {
            // .so лежат в jniLibs/arm64-v8a и извлекаются в nativeLibraryDir:
            // W^X (API 29+) разрешает загрузку/исполнение только оттуда.
            useLegacyPackaging = true
        }
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_1_8
        targetCompatibility = JavaVersion.VERSION_1_8
    }
    kotlinOptions { jvmTarget = "1.8" }
    buildFeatures { aidl = true }
    sourceSets["main"].apply {
        manifest.srcFile("src/main/AndroidManifest.xml")
        java.setSrcDirs(listOf("src/main/kotlin"))
        aidl.setSrcDirs(listOf("src/main/aidl"))
    }
}

dependencies {
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.8.1")
}


// Windows-квирк aidl.exe: он вставляет в шапку сгенерированного Java путь к
// временному файлу вида C:\Users\..., а javac запрещает \u в комментариях
// ("illegal unicode escape"). Правим ТОЛЬКО строку-комментарий "* Using:" —
// сам AIDL-контракт и сгенерированный код не меняются.
tasks.withType<com.android.build.gradle.tasks.AidlCompile>().configureEach {
    outputs.upToDateWhen { false }
    doLast {
        val outDir = sourceOutputDir.get().asFile
        outDir.walkTopDown().filter { it.isFile && it.extension == "java" }.forEach { f ->
            val text = f.readText(Charsets.UTF_8)
            val fixed = Regex("(?m)^( \\* Using:.*)$").replace(text) { m ->
                m.groupValues[1].replace('\\', '/')
            }
            if (fixed != text) f.writeText(fixed, Charsets.UTF_8)
        }
    }
}
