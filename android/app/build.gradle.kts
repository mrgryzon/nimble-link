// SPDX-License-Identifier: GPL-3.0-or-later

import java.util.Properties
import javax.inject.Inject
import org.gradle.process.ExecOperations

plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.compose.compiler)
}

// The release key lives outside the repository (android/README.md).
val signingPropertiesPath: String? = providers.gradleProperty("nibble.signingProperties")
    .orElse(providers.environmentVariable("NIBBLE_SIGNING_PROPERTIES"))
    .orNull
    ?.takeIf { it.isNotBlank() }

/** The signing properties, or null when none are configured. Fails when they are unusable. */
fun releaseSigning(): Properties? {
    val path = signingPropertiesPath ?: return null
    val file = rootProject.file(path)
    if (!file.isFile) throw GradleException("Release signing: no properties file at $file")
    val properties = Properties().apply { file.reader().use { load(it) } }
    val missing = listOf("storeFile", "storePassword", "keyAlias", "keyPassword")
        .filter { properties.getProperty(it).isNullOrEmpty() }
    if (missing.isNotEmpty()) {
        throw GradleException("Release signing: $file lacks ${missing.joinToString()}")
    }
    // A relative storeFile is relative to the properties file.
    val store = file.parentFile.resolve(properties.getProperty("storeFile"))
    if (!store.isFile) throw GradleException("Release signing: no keystore at $store (storeFile in $file)")
    properties.setProperty("storeFile", store.path)
    return properties
}

android {
    namespace = "io.github.mrgryzon.nibble"
    compileSdk = libs.versions.compileSdk.get().toInt()
    ndkVersion = libs.versions.ndk.get()
    buildToolsVersion = libs.versions.buildTools.get()

    defaultConfig {
        applicationId = "io.github.mrgryzon.nibble"
        minSdk = libs.versions.minSdk.get().toInt()
        targetSdk = libs.versions.targetSdk.get().toInt()
        versionCode = 1
        versionName = "0.0.0"
        ndk {
            abiFilters += listOf("arm64-v8a", "x86_64")
        }
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"
    }

    val releaseKey = releaseSigning()?.let { properties ->
        signingConfigs.create("release") {
            storeFile = File(properties.getProperty("storeFile"))
            storePassword = properties.getProperty("storePassword")
            keyAlias = properties.getProperty("keyAlias")
            keyPassword = properties.getProperty("keyPassword")
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            signingConfig = releaseKey
        }
    }

    buildFeatures {
        compose = true
    }
}

if (signingPropertiesPath == null) {
    // A task action, so that the line also shows when the configuration comes from the cache.
    tasks.matching { it.name == "assembleRelease" }.configureEach {
        doLast {
            logger.lifecycle(
                "Release APK is UNSIGNED: set nibble.signingProperties or " +
                    "NIBBLE_SIGNING_PROPERTIES (android/README.md).",
            )
        }
    }
}

/** The licences of the software inside the app, as an asset: `cargo xtask notices` writes them. */
abstract class NoticesTask @Inject constructor(private val exec: ExecOperations) : DefaultTask() {
    @get:Input abstract val workspaceDir: Property<String>
    @get:Input abstract val libraries: Property<ResolvedComponentResult>
    @get:OutputDirectory abstract val outputDir: DirectoryProperty

    init {
        // cargo knows when the crates changed.
        outputs.upToDateWhen { false }
    }

    @TaskAction
    fun write() {
        val seen = mutableSetOf<ResolvedComponentResult>()
        val open = mutableListOf(libraries.get())
        while (open.isNotEmpty()) {
            val next = open.removeAt(open.lastIndex)
            if (!seen.add(next)) continue
            next.dependencies.filterIsInstance<ResolvedDependencyResult>()
                // A constraint only pins a version.
                .filterNot { it.isConstraint }
                .forEach { open += it.selected }
        }
        val modules = temporaryDir.resolve("modules.txt")
        modules.writeText(
            seen.mapNotNull { (it.id as? ModuleComponentIdentifier)?.displayName }
                .sorted()
                .joinToString("\n"),
        )
        exec.exec {
            workingDir(workspaceDir.get())
            commandLine(
                "cargo", "run", "--locked", "--quiet", "-p", "xtask", "--", "notices",
                "--android", modules.path, outputDir.file("third-party.txt").get().asFile.path,
            )
        }
    }
}

androidComponents {
    onVariants { variant ->
        val notices = tasks.register<NoticesTask>("${variant.name}Notices") {
            workspaceDir.set(rootDir.parent)
            libraries.set(variant.runtimeConfiguration.incoming.resolutionResult.rootComponent)
        }
        variant.sources.assets?.addGeneratedSourceDirectory(notices, NoticesTask::outputDir)
    }
}

dependencies {
    implementation(project(":core"))
    implementation(platform(libs.androidx.compose.bom))
    implementation(libs.androidx.compose.material3)
    implementation(libs.androidx.activity.compose)
    // FileProvider; already there through the line above.
    implementation(libs.androidx.core)
    implementation(libs.androidx.camera.camera2)
    implementation(libs.androidx.camera.compose)
    implementation(libs.androidx.camera.lifecycle)
    implementation(libs.zxing.core)
    // Dispatchers.Main.
    implementation(libs.kotlinx.coroutines.android)
    testImplementation(libs.junit)
    androidTestImplementation(libs.junit)
    androidTestImplementation(libs.androidx.test.runner)
}
