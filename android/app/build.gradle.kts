plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.kotlin.android)
}

android {
    namespace = "org.xinutec.messages"
    compileSdk = 36
    // The build-tools version the read-only nix SDK provides.
    buildToolsVersion = "36.0.0"

    defaultConfig {
        // The app's own origin: its links open in the app (the manifest's VIEW
        // filter, required of every WebView app; the shell's ownLink checks it).
        manifestPlaceholders += mapOf("appScheme" to "https", "appHost" to "messages.xinutec.org")
        applicationId = "org.xinutec.messages"
        // minSdk 26: the system WebView is Chromium.
        minSdk = 26
        targetSdk = 36
        // The plan that installs this (`plan-run android-<phone>`) passes the
        // number it holds the phone to: commits touching this tree and the shell's.
        // A hand build is 1, which that plan reads as stale.
        versionCode = providers.gradleProperty("versionCode").map(String::toInt).getOrElse(1)
        versionName = "0.1"
    }

    buildTypes {
        // Sideloaded: no shrinking, debug-signed.
        release {
            isMinifyEnabled = false
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}

kotlin {
    compilerOptions {
        jvmTarget.set(org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17)
        allWarningsAsErrors.set(true)
    }
}

// A clear message when the shell is missing. Resolved against rootDir, as
// settings.gradle.kts includes it.
require(rootDir.resolve("../../ui-harness/android").isDirectory) {
    "ui-harness must be checked out beside this repo (~/Code/ui-harness)"
}

dependencies {
    // The shared WebView shell (ui-harness/android), a project by path via
    // settings.gradle.kts; it brings androidx.activity.
    implementation("org.xinutec:shell")
    // core-ktx for the prefs and insets KTX.
    implementation(libs.androidx.core.ktx)
    // WorkManager: the hourly check for new messages (NewMessagesWorker). HTTP and
    // JSON come from the framework.
    implementation(libs.androidx.work)

    testImplementation(libs.junit)
    // Android's org.json on the unit-test classpath is a stub that throws; the
    // real one, so the parser is exercised.
    testImplementation(libs.json)
}
