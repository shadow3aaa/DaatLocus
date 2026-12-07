import java.util.Properties

plugins {
    id("com.android.application")
    id("rust")
}

// Application identity, version, and Rust project location, maintained by
// cargo-tessera from tessera.toml and Cargo.toml.
val tessera = Properties().apply {
    rootProject.file("tessera.properties").reader().use(::load)
}

val signingProperties = rootProject.file("signing/release.properties")
// Use the local copy, not the original storeFile path saved in the properties.
val releaseKeystore = signingProperties.resolveSibling("release.p12")

android {
    namespace = "org.daatlocus.dl"
    sourceSets.getByName("main").res.srcDir("src/main/tessera-res")
    sourceSets.getByName("main").jniLibs.srcDir("../../../../target/android-runtime/jni")
    sourceSets.getByName("main").assets.srcDir("../../../../target/android-runtime/assets")
    packaging {
        // uProot is launched as a real file from ApplicationInfo.nativeLibraryDir.
        jniLibs.useLegacyPackaging = true
        jniLibs.keepDebugSymbols.add("**/libuproot.so")
    }
    compileSdk = 35
    defaultConfig {
        applicationId = tessera.getProperty("applicationId")
        minSdk = 24
        targetSdk = 35
        ndk { abiFilters.add("arm64-v8a") }
        versionCode = tessera.getProperty("versionCode").toInt()
        versionName = tessera.getProperty("versionName")
        manifestPlaceholders["tesseraLibName"] = tessera.getProperty("libName")
    }
    val localReleaseSigning = if (signingProperties.exists() || releaseKeystore.exists()) {
        require(signingProperties.isFile && releaseKeystore.isFile) {
            "Android release signing requires both signing/release.properties and signing/release.p12."
        }
        val credentials = Properties().apply { signingProperties.inputStream().use(::load) }
        val alias = requireNotNull(credentials.getProperty("keyAlias")?.takeIf { it.isNotBlank() }) {
            "Missing keyAlias in signing/release.properties."
        }
        val password = requireNotNull(credentials.getProperty("password")?.takeIf { it.isNotEmpty() }) {
            "Missing password in signing/release.properties."
        }
        signingConfigs.create("localRelease") {
            storeFile = releaseKeystore
            storeType = "PKCS12"
            keyAlias = alias
            storePassword = password
            keyPassword = password
        }
    } else null
    buildTypes {
        getByName("debug") {
            isDebuggable = true
            isJniDebuggable = true
            isMinifyEnabled = false
            packaging {
                jniLibs.keepDebugSymbols.add("*/arm64-v8a/*.so")
                jniLibs.keepDebugSymbols.add("*/armeabi-v7a/*.so")
                jniLibs.keepDebugSymbols.add("*/x86/*.so")
                jniLibs.keepDebugSymbols.add("*/x86_64/*.so")
            }
        }
        getByName("release") {
            signingConfig = localReleaseSigning
            isMinifyEnabled = true
            proguardFiles(
                *fileTree(".") { include("**/*.pro") }
                    .plus(getDefaultProguardFile("proguard-android-optimize.txt"))
                    .toList().toTypedArray()
            )
        }
    }
}

rust {
    rootDirRel = tessera.getProperty("rustRoot")
    profilingOutput = System.getenv("TESSERA_PROFILING_OUTPUT")
    debugDirtyOverlay = System.getenv("TESSERA_DEBUG_DIRTY_OVERLAY") == "1"
}

// Match Tessera #292 when an older cargo-tessera regenerates buildSrc.
// Rust build must deliver the pruned assets before Gradle merges them.
afterEvaluate {
    for (profile in listOf("Debug", "Release")) {
        for (arch in listOf("Universal", "Arm64")) {
            val variant = "$arch$profile"
            val rustBuild = tasks.findByName("rustBuild$variant") ?: continue
            tasks.named("merge${variant}Assets") { dependsOn(rustBuild) }
        }
    }
}

dependencies {
    implementation("androidx.activity:activity:1.8.0")
    implementation("androidx.games:games-activity:4.4.0")
    implementation("androidx.appcompat:appcompat:1.6.1")
}

// Plugin module dependencies, maintained by cargo-tessera.
apply(from = rootProject.file("tessera.build.gradle.kts"))
