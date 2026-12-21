import java.util.Properties
import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("rust")
}

val tauriProperties = Properties().apply {
    val propFile = file("tauri.properties")
    if (propFile.exists()) {
        propFile.inputStream().use { load(it) }
    }
}

android {
    compileSdk = 37
    namespace = "com.pocketrisu.app"
    defaultConfig {
        manifestPlaceholders["usesCleartextTraffic"] = "false"
        applicationId = "com.pocketrisu.app"
        minSdk = 24
        targetSdk = 37
        versionCode = tauriProperties.getProperty("tauri.android.versionCode", "1").toInt()
        versionName = tauriProperties.getProperty("tauri.android.versionName", "1.0")
    }
    val releaseKeystorePath = System.getenv("POCKETRISU_ANDROID_KEYSTORE_PATH")?.trim().orEmpty()
    val releaseKeystorePassword = System.getenv("POCKETRISU_ANDROID_KEYSTORE_PASSWORD")?.trim().orEmpty()
    val releaseKeyAlias = System.getenv("POCKETRISU_ANDROID_KEY_ALIAS")?.trim().orEmpty()
    val releaseKeyPassword = System.getenv("POCKETRISU_ANDROID_KEY_PASSWORD")?.trim().orEmpty()
    val hasCompleteReleaseSigning = releaseKeystorePath.isNotEmpty() &&
        file(releaseKeystorePath).isFile &&
        releaseKeystorePassword.isNotEmpty() &&
        releaseKeyAlias.isNotEmpty() &&
        releaseKeyPassword.isNotEmpty()
    val isReleaseTagBuild = System.getenv("GITHUB_REF")?.startsWith("refs/tags/v") == true
    val allowDebugReleaseSigning = !isReleaseTagBuild &&
        System.getenv("POCKETRISU_ANDROID_ALLOW_DEBUG_SIGNING")?.trim().equals("true", ignoreCase = true)
    val wantsReleaseTask = gradle.startParameter.taskNames.any {
        it.contains("Release", ignoreCase = true) || it.equals("bundle", ignoreCase = true)
    }
    if (wantsReleaseTask && !hasCompleteReleaseSigning && !allowDebugReleaseSigning) {
        throw GradleException(
            "Android release signing is not configured (fail-closed). Set POCKETRISU_ANDROID_KEYSTORE_PATH " +
                "(existing file), POCKETRISU_ANDROID_KEYSTORE_PASSWORD, POCKETRISU_ANDROID_KEY_ALIAS, and " +
                "POCKETRISU_ANDROID_KEY_PASSWORD, or build a debug APK (or set POCKETRISU_ANDROID_ALLOW_DEBUG_SIGNING=true outside v* tag builds)."
        )
    }
    signingConfigs {
        if (hasCompleteReleaseSigning) {
            create("release") {
                storeFile = file(releaseKeystorePath)
                storePassword = releaseKeystorePassword
                keyAlias = releaseKeyAlias
                keyPassword = releaseKeyPassword
            }
        }
    }
    buildTypes {
        getByName("debug") {
            manifestPlaceholders["usesCleartextTraffic"] = "true"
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
            if (hasCompleteReleaseSigning) {
                signingConfig = signingConfigs.getByName("release")
            } else if (allowDebugReleaseSigning) {
                signingConfig = signingConfigs.getByName("debug")
            }
            optimization {
               enable = true
            }
            proguardFiles(
                *fileTree(".") {
                  include("**/*.pro")
                  exclude("build/**")
                }.files.toTypedArray()
            )
        }
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_1_8
        targetCompatibility = JavaVersion.VERSION_1_8
    }
    buildFeatures {
        buildConfig = true
    }
}

kotlin {
    compilerOptions {
        jvmTarget = JvmTarget.JVM_1_8
    }
}

rust {
    rootDirRel = "../../../"
}

dependencies {
    implementation("androidx.webkit:webkit:1.14.0")
    implementation("androidx.appcompat:appcompat:1.7.1")
    implementation("androidx.activity:activity-ktx:1.10.1")
    implementation("com.google.android.material:material:1.12.0")
    implementation("androidx.lifecycle:lifecycle-process:2.10.0")
    testImplementation("junit:junit:4.13.2")
    androidTestImplementation("androidx.test.ext:junit:1.1.4")
    androidTestImplementation("androidx.test.espresso:espresso-core:3.5.0")
}

apply(from = file("tauri.build.gradle.kts"))

afterEvaluate {
    tasks.findByName("testUniversalDebugUnitTest")?.let { universalTest ->
        if (tasks.findByName("testDebugUnitTest") == null) {
            tasks.register("testDebugUnitTest") {
                dependsOn(universalTest)
            }
        }
    }
}
