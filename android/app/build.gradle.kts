plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "xyz.pearos.pearconnect"
    compileSdk = 35

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    kotlinOptions {
        jvmTarget = "17"
    }

    defaultConfig {
        applicationId = "xyz.pearos.pearconnect"
        minSdk = 26
        targetSdk = 35
        versionCode = 2
        versionName = "0.2.0"
    }
}

dependencies {
    implementation("com.journeyapps:zxing-android-embedded:4.3.0")
    // The scanner's CaptureActivity uses ContextCompat but doesn't bring androidx.core itself.
    implementation("androidx.core:core:1.13.1")
}
