plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

fun readCargoVersion(): String {
    val cargoToml = rootProject.file("../Cargo.toml")
    if (!cargoToml.exists()) return "0.0.0" // no Cargo.toml: fail obvious, never ship a stale version
    val match = Regex("""(?m)^version\s*=\s*"([^"]+)"""").find(cargoToml.readText())
    return match?.groupValues?.get(1) ?: "0.0.0"
}

fun versionToCode(ver: String): Int {
    val parts = ver.split(".").mapNotNull { it.toIntOrNull() }
    val major = parts.getOrElse(0) { 1 }
    val minor = parts.getOrElse(1) { 0 }
    val patch = parts.getOrElse(2) { 0 }
    return major * 10000 + minor * 100 + patch
}

val appVersion = readCargoVersion()

android {
    namespace = "io.iterform.ariadne"
    compileSdk = 34

    defaultConfig {
        applicationId = "io.iterform.ariadne"
        minSdk = 26
        targetSdk = 34
        versionCode = versionToCode(appVersion)
        versionName = appVersion

        ndk {
            abiFilters += listOf("arm64-v8a")
        }
    }

    signingConfigs {
        val ksPath = System.getenv("ANDROID_KEYSTORE_PATH")
        if (!ksPath.isNullOrBlank()) {
            create("release") {
                storeFile = file(ksPath)
                storePassword = System.getenv("ANDROID_KEYSTORE_PASSWORD") ?: ""
                keyAlias = System.getenv("ANDROID_KEY_ALIAS") ?: ""
                keyPassword = System.getenv("ANDROID_KEY_PASSWORD") ?: ""
            }
        }
    }

    buildTypes {
        debug {
            isDebuggable = true
        }
        release {
            isMinifyEnabled = false
            signingConfig = signingConfigs.findByName("release") ?: signingConfigs.getByName("debug")
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    kotlinOptions {
        jvmTarget = "17"
    }

    packaging {
        jniLibs {
            // Required on Android 10-15 so libariadne.so is extracted to nativeLibraryDir
            // with execute permission and can be launched via ProcessBuilder.
            useLegacyPackaging = true
        }
    }
}
