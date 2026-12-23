// The Android library: the Kotlin API over the Rust core. The core and its
// generated bindings come from scripts/build-android.sh; run it first.
plugins {
    id("com.android.library")
    id("org.jetbrains.kotlin.android")
    id("org.jetbrains.kotlin.plugin.serialization")
    `maven-publish`
}

group = "dev.iii"
// The release version, from the workspace's Cargo.toml, which the release bumps.
version =
    Regex("""\[workspace\.package\][^\[]*?\nversion\s*=\s*"([^"]+)"""")
        .find(rootDir.resolve("../../../Cargo.toml").readText())
        ?.groupValues
        ?.get(1)
        ?: error("no [workspace.package] version in the repository's Cargo.toml")

android {
    namespace = "dev.iii.sdk"
    compileSdk = 36

    defaultConfig {
        minSdk = 26
        consumerProguardFiles("consumer-rules.pro")
    }

    // Written by scripts/build-android.sh, outside build/ so `clean` keeps them.
    sourceSets["main"].java.srcDir("generated/uniffi/kotlin")
    sourceSets["main"].jniLibs.srcDir("generated/uniffi/jniLibs")

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    publishing {
        singleVariant("release") { withSourcesJar() }
    }

    testOptions.unitTests.all {
        // The JVM tests load the core built for this machine.
        val hostLibDir = project.findProperty("iii.hostLibDir")?.toString() ?: ""
        it.systemProperty("jna.library.path", hostLibDir)
        // A rebuilt core is a different run.
        if (hostLibDir.isNotEmpty()) {
            it.inputs.files(fileTree(hostLibDir) { include("libiii_ffi.*") })
        }
        val fixtures = rootDir.resolve("../../fixtures/protocol/observe")
        it.inputs.dir(fixtures)
        it.systemProperty("iii.observeFixtures", fixtures.absolutePath)
        val engineUrl = System.getenv("III_URL") ?: ""
        it.environment("III_URL", engineUrl)
        // A different engine (or none) is a different run.
        it.inputs.property("iii.url", engineUrl)
        it.testLogging { events("passed", "skipped", "failed"); showStandardStreams = true }
    }
}

kotlin {
    compilerOptions { jvmTarget.set(org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17) }
}

dependencies {
    implementation("net.java.dev.jna:jna:5.17.0@aar")
    api("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.11.0")
    api("org.jetbrains.kotlinx:kotlinx-serialization-json:1.9.0")

    testImplementation("net.java.dev.jna:jna:5.17.0")
    testImplementation("com.squareup.okhttp3:mockwebserver:4.12.0")
    testImplementation("org.jetbrains.kotlinx:kotlinx-coroutines-test:1.11.0")
    testImplementation(kotlin("test-junit"))
}

publishing {
    publications {
        register<MavenPublication>("release") {
            groupId = "dev.iii"
            artifactId = "iii-sdk-android"
            afterEvaluate { from(components["release"]) }
        }
    }
}
