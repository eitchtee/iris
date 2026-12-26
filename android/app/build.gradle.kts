import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.kotlin.android)
    alias(libs.plugins.kotlin.compose)
    alias(libs.plugins.kotlin.serialization)
}

// The one of the desktop app, so that a release has one version.
val irisVersion = providers.fileContents(rootProject.layout.projectDirectory.file("../Cargo.toml")).asText.map {
    Regex("""\[workspace\.package]\s+version = "([^"]+)"""").find(it)!!.groupValues[1]
}.get()

// Only emulators are x86_64.
val abis = mapOf("Debug" to listOf("arm64-v8a", "x86_64"), "Release" to listOf("arm64-v8a"))

android {
    namespace = "com.iris.android"
    compileSdk = 35

    defaultConfig {
        applicationId = "com.iris.android"
        minSdk = 26
        targetSdk = 35
        versionName = irisVersion
        // 0.1.12 is 112. Pre-releases of a version share its code.
        versionCode = irisVersion.substringBefore('-').split('.')
            .fold(0) { code, part -> code * 100 + part.toInt() }
    }

    // Without these variables a release gets the debug key of the computer that builds it.
    val keystore = System.getenv("ANDROID_KEYSTORE_PATH")?.takeIf { it.isNotEmpty() }
    if (keystore != null) {
        signingConfigs.create("release") {
            storeFile = file(keystore)
            storePassword = System.getenv("ANDROID_KEYSTORE_PASSWORD")
            keyAlias = System.getenv("ANDROID_KEY_ALIAS")
            keyPassword = System.getenv("ANDROID_KEY_PASSWORD")
        }
    }

    buildTypes {
        debug { ndk { abiFilters += abis.getValue("Debug") } }
        release {
            ndk { abiFilters += abis.getValue("Release") }
            signingConfig = signingConfigs.getByName(if (keystore != null) "release" else "debug")
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    buildFeatures {
        compose = true
        buildConfig = true
    }
}

kotlin {
    compilerOptions { jvmTarget = JvmTarget.JVM_17 }
}

// Without it the app builds, but crashes as soon as it starts.
abis.forEach { (variant, names) ->
    val checkNativeLibraries = tasks.register("check${variant}NativeLibraries") {
        val libraries = names.map {
            layout.projectDirectory.file("src/main/jniLibs/$it/libiris_android_core.so").asFile
        }
        doLast {
            libraries.filterNot { it.exists() }.forEach {
                throw GradleException("$it is missing. Run android/build-rust.ps1 or android/build-rust.sh first.")
            }
        }
    }
    tasks.matching { it.name == "merge${variant}NativeLibs" }.configureEach { dependsOn(checkNativeLibraries) }
}

dependencies {
    implementation(platform(libs.compose.bom))
    implementation(libs.activity.compose)
    implementation(libs.compose.material3)
    implementation(libs.compose.window.size)
    implementation(libs.lifecycle.runtime.compose)
    implementation(libs.lifecycle.viewmodel.compose)
    implementation(libs.serialization.json)
    testImplementation(libs.junit)
}
