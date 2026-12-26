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
        ndk { abiFilters += listOf("arm64-v8a", "x86_64") }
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
val checkNativeLibraries by tasks.registering {
    val libraries = listOf("arm64-v8a", "x86_64").map {
        layout.projectDirectory.file("src/main/jniLibs/$it/libiris_android_core.so").asFile
    }
    doLast {
        libraries.filterNot { it.exists() }.forEach {
            throw GradleException("$it is missing. Run android/build-rust.ps1 or android/build-rust.sh first.")
        }
    }
}
tasks.matching { it.name.startsWith("merge") && it.name.endsWith("NativeLibs") }.configureEach {
    dependsOn(checkNativeLibraries)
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
