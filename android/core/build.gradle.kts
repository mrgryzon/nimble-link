// SPDX-License-Identifier: GPL-3.0-or-later

import javax.inject.Inject
import org.gradle.process.ExecOperations

plugins {
    alias(libs.plugins.android.library)
}

/** The Cargo workspace: the repository root. */
val cargoWorkspace: File = rootDir.parentFile
val minSdkPin: Int = libs.versions.minSdk.get().toInt()
val rustAbis = listOf("arm64-v8a", "x86_64")

android {
    namespace = "io.github.mrgryzon.nibble.core"
    compileSdk = libs.versions.compileSdk.get().toInt()
    ndkVersion = libs.versions.ndk.get()
    buildToolsVersion = libs.versions.buildTools.get()

    defaultConfig {
        minSdk = minSdkPin
        ndk {
            abiFilters += rustAbis
        }
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"
    }

    // The same tests run on the JVM (host library) and on a device (the APK's libraries).
    sourceSets {
        listOf("test", "androidTest").forEach {
            getByName(it).kotlin.directories += "src/sharedTest/kotlin"
        }
    }
}

/** `cargo ndk` for both ABIs into a jniLibs-shaped directory (<abi>/libnibble_ffi.so). */
abstract class CargoNdkTask @Inject constructor(private val exec: ExecOperations) : DefaultTask() {
    @get:Input abstract val workspaceDir: Property<String>
    @get:Input abstract val ndkDir: Property<String>
    @get:Input abstract val abis: ListProperty<String>
    @get:Input abstract val platform: Property<Int>
    @get:OutputDirectory abstract val outputDir: DirectoryProperty

    init {
        // cargo does its own up-to-date checking; always ask it.
        outputs.upToDateWhen { false }
    }

    @TaskAction
    fun build() {
        val args = mutableListOf("cargo", "ndk")
        abis.get().forEach { args += listOf("-t", it) }
        args += listOf(
            "--platform", platform.get().toString(),
            "-o", outputDir.get().asFile.path,
            "build", "--release", "--locked", "-p", "nibble-ffi",
        )
        exec.exec {
            workingDir(workspaceDir.get())
            environment("ANDROID_NDK_HOME", ndkDir.get())
            commandLine(args)
        }
    }
}

val cargoNdk = tasks.register<CargoNdkTask>("cargoNdk") {
    workspaceDir.set(cargoWorkspace.path)
    // The NDK that AGP resolves from ndkVersion, not whatever is on PATH.
    ndkDir.set(androidComponents.sdkComponents.ndkDirectory.map { it.asFile.path })
    abis.set(rustAbis)
    platform.set(minSdkPin)
    outputDir.set(layout.buildDirectory.dir("rust/jniLibs"))
}

androidComponents {
    onVariants { variant ->
        variant.sources.jniLibs?.addGeneratedSourceDirectory(cargoNdk, CargoNdkTask::outputDir)
    }
}

// The JVM unit tests load the host build of the library through JNA.
val cargoHost = tasks.register<Exec>("cargoHost") {
    // One cargo build at a time.
    mustRunAfter(cargoNdk)
    workingDir(cargoWorkspace)
    commandLine(
        "cargo", "build", "--locked", "-p", "nibble-ffi",
        "--target-dir", cargoWorkspace.resolve("target").path,
    )
}

tasks.withType<Test>().configureEach {
    dependsOn(cargoHost)
    val hostLibraryDir = cargoWorkspace.resolve("target/debug")
    // A change in Rust alone must run the tests again.
    inputs.file(hostLibraryDir.resolve(System.mapLibraryName("nibble_ffi")))
    systemProperty("jna.library.path", hostLibraryDir.path)
}

dependencies {
    // `api`: the public signatures use Flow.
    api(libs.kotlinx.coroutines.core)
    // The aar carries libjnidispatch.so for Android, the jar the one for the host.
    implementation(libs.jna) { artifact { type = "aar" } }
    testImplementation(libs.jna)
    testImplementation(libs.junit)
    androidTestImplementation(libs.junit)
    androidTestImplementation(libs.androidx.test.runner)
}
