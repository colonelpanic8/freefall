import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.compose.compiler)
    alias(libs.plugins.kotlin.serialization)
    alias(libs.plugins.ktlint)
}

val releaseSigningEnvironment =
    mapOf(
        "ANDROID_KEYSTORE_FILE" to providers.environmentVariable("ANDROID_KEYSTORE_FILE").orNull,
        "ANDROID_KEYSTORE_PASSWORD" to providers.environmentVariable("ANDROID_KEYSTORE_PASSWORD").orNull,
        "ANDROID_KEY_ALIAS" to providers.environmentVariable("ANDROID_KEY_ALIAS").orNull,
        "ANDROID_KEY_PASSWORD" to providers.environmentVariable("ANDROID_KEY_PASSWORD").orNull,
    )
val configuredSigningValues = releaseSigningEnvironment.filterValues { !it.isNullOrBlank() }

require(configuredSigningValues.isEmpty() || configuredSigningValues.size == releaseSigningEnvironment.size) {
    "Release signing is partially configured; provide every ANDROID_KEYSTORE_* and ANDROID_KEY_* value."
}

// Keep release minification off because WebRTC's JNI_OnLoad aborts under R8 minification.
val minifyRelease = (providers.gradleProperty("freefall.minifyRelease").orNull ?: "false").toBoolean()

android {
    namespace = "io.github.colonelpanic8.freefall"
    compileSdk {
        version = release(37) { minorApiLevel = 1 }
    }
    buildToolsVersion = "37.0.0"

    defaultConfig {
        applicationId = "io.github.colonelpanic8.freefall"
        minSdk = 24
        targetSdk = 37
        versionCode = providers.environmentVariable("FREEFALL_VERSION_CODE").orNull?.toInt() ?: 3001
        versionName = providers.environmentVariable("FREEFALL_VERSION_NAME").orNull ?: "0.29.0-dev"
    }

    if (configuredSigningValues.isNotEmpty()) {
        signingConfigs.create("release") {
            storeFile = file(checkNotNull(releaseSigningEnvironment["ANDROID_KEYSTORE_FILE"]))
            storePassword = releaseSigningEnvironment["ANDROID_KEYSTORE_PASSWORD"]
            keyAlias = releaseSigningEnvironment["ANDROID_KEY_ALIAS"]
            keyPassword = releaseSigningEnvironment["ANDROID_KEY_PASSWORD"]
        }
    }

    buildTypes {
        debug {
            applicationIdSuffix = ".debug"
            versionNameSuffix = "-debug"
        }
        release {
            isMinifyEnabled = minifyRelease
            isShrinkResources = minifyRelease
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro",
            )
            if (configuredSigningValues.isNotEmpty()) {
                signingConfig = signingConfigs.getByName("release")
            }
        }
    }

    buildFeatures {
        aidl = true
        compose = true
        buildConfig = true
    }

    compileOptions {
        isCoreLibraryDesugaringEnabled = true
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    lint {
        abortOnError = true
        checkDependencies = true
        warningsAsErrors = true
        // Prevent external Maven releases from breaking reproducible CI builds.
        disable += setOf("AndroidGradlePluginVersion", "GradleDependency", "NewerVersionAvailable")
    }

    packaging {
        resources.excludes +=
            setOf("/META-INF/{AL2.0,LGPL2.1}", "/META-INF/DEPENDENCIES", "/about.html")
    }
}

kotlin {
    compilerOptions {
        jvmTarget = JvmTarget.JVM_17
    }
}

ktlint {
    version.set("1.8.0")
    android.set(true)
}

dependencies {
    coreLibraryDesugaring(libs.desugar.jdk.libs.nio)
    implementation(project(":watch-link"))
    implementation(platform(libs.androidx.compose.bom))
    implementation(libs.androidx.activity.compose)
    implementation(libs.androidx.compose.foundation)
    implementation(libs.androidx.compose.material.icons.core)
    implementation(libs.androidx.compose.material3)
    implementation(libs.androidx.compose.ui)
    implementation(libs.androidx.compose.ui.tooling.preview)
    implementation(libs.androidx.core.ktx)
    // Play services brings Fragment 1.0, which breaks Activity Result.
    implementation(libs.androidx.fragment)
    implementation(libs.androidx.lifecycle.runtime.compose)
    implementation(libs.androidx.lifecycle.runtime.ktx)
    implementation(libs.kotlinx.coroutines.android)
    implementation(libs.kotlinx.coroutines.play.services)
    implementation(libs.kotlinx.serialization.json)
    implementation(libs.okhttp)
    implementation(libs.play.services.wearable)
    implementation(libs.shizuku.api)
    implementation(libs.shizuku.provider)
    implementation(libs.webrtc)

    debugImplementation(libs.androidx.compose.ui.tooling)
    testImplementation(libs.junit)
    testImplementation(libs.kotlinx.coroutines.test)
    testImplementation(libs.okhttp.mockwebserver)
    testImplementation(libs.okhttp.tls)
}
