import javax.inject.Inject

plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.kotlin.compose)
}

// ABIs to build the Rust library for: devices and the emulator.
val rustAbis = listOf("arm64-v8a", "x86_64")
val cargoWorkspace: Directory = rootProject.layout.projectDirectory.dir("..")

android {
    namespace = "dev.irohdirect.browser"
    // SDK components come read-only from flake.nix, so pin them here rather
    // than letting AGP try to download its defaults.
    // GeckoView 158 requires compileSdk 37.2.
    compileSdk {
        version = release(37) { minorApiLevel = 2 }
    }
    buildToolsVersion = "37.0.0"
    ndkVersion = "29.0.14206865"

    defaultConfig {
        applicationId = "dev.irohdirect.browser"
        minSdk = 26
        targetSdk = 36
        versionCode = 1
        versionName = "0.1.0"
        ndk { abiFilters += rustAbis }
    }

    buildFeatures {
        compose = true
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}

dependencies {
    implementation(libs.geckoview)
    // uniffi's Kotlin bindings call into the .so through JNA.
    implementation(libs.jna) { artifact { type = "aar" } }
    implementation(libs.kotlinx.coroutines.android)

    implementation(platform(libs.androidx.compose.bom))
    implementation(libs.androidx.compose.ui)
    implementation(libs.androidx.compose.material3)
    implementation(libs.androidx.compose.material.icons.core)
    implementation(libs.androidx.core)
    implementation(libs.androidx.activity.compose)
    implementation(libs.androidx.lifecycle.runtime.compose)
    implementation(libs.androidx.lifecycle.viewmodel.compose)
}

/**
 * Builds tunnel-ffi for each ABI with cargo-ndk, laid out as jniLibs. Only
 * libtunnel_ffi.so is kept: iroh and iroh-relay also declare cdylibs, which
 * cargo-ndk would copy along.
 */
abstract class CargoNdkTask @Inject constructor(private val exec: ExecOperations) : DefaultTask() {
    @get:Input abstract val abis: ListProperty<String>
    @get:Internal abstract val workspaceDir: DirectoryProperty
    @get:OutputDirectory abstract val outputDir: DirectoryProperty

    @TaskAction
    fun build() {
        exec.exec {
            workingDir = workspaceDir.get().asFile
            commandLine(
                listOf("cargo", "ndk") +
                    abis.get().flatMap { listOf("-t", it) } +
                    listOf("-o", outputDir.get().asFile.path, "build", "--release", "-p", "tunnel-ffi"),
            )
        }
        outputDir.get().asFile.walk()
            .filter { it.isFile && it.name != "libtunnel_ffi.so" }
            .forEach { it.delete() }
    }
}

/** Generates the Kotlin bindings from the built library's uniffi metadata. */
abstract class UniffiBindgenTask @Inject constructor(private val exec: ExecOperations) : DefaultTask() {
    @get:InputDirectory abstract val jniLibs: DirectoryProperty
    @get:Internal abstract val workspaceDir: DirectoryProperty
    @get:OutputDirectory abstract val outputDir: DirectoryProperty

    @TaskAction
    fun generate() {
        val library = jniLibs.get().asFile.walk().first { it.name == "libtunnel_ffi.so" }
        exec.exec {
            workingDir = workspaceDir.get().asFile
            commandLine(
                "cargo", "run", "-q", "-p", "uniffi-bindgen", "--",
                "generate", "--library", library.path,
                "--language", "kotlin", "--no-format",
                "--out-dir", outputDir.get().asFile.path,
            )
        }
    }
}

/** Copies the built-in WebExtension into assets/extension/. */
abstract class ExtensionAssetsTask @Inject constructor(private val fs: FileSystemOperations) : DefaultTask() {
    @get:InputDirectory abstract val source: DirectoryProperty
    @get:OutputDirectory abstract val outputDir: DirectoryProperty

    @TaskAction
    fun copy() {
        fs.sync {
            from(source)
            into(outputDir.dir("extension"))
        }
    }
}

val extensionAssets = tasks.register<ExtensionAssetsTask>("extensionAssets") {
    source.set(cargoWorkspace.dir("extension"))
    outputDir.set(layout.buildDirectory.dir("generated/extension-assets"))
}

val cargoNdk = tasks.register<CargoNdkTask>("cargoNdk") {
    abis.set(rustAbis)
    workspaceDir.set(cargoWorkspace)
    outputDir.set(layout.buildDirectory.dir("rust/jniLibs"))
    // Cargo does its own incremental builds; always let it decide.
    outputs.upToDateWhen { false }
}

val uniffiBindgen = tasks.register<UniffiBindgenTask>("uniffiBindgen") {
    jniLibs.set(cargoNdk.flatMap { it.outputDir })
    workspaceDir.set(cargoWorkspace)
    outputDir.set(layout.buildDirectory.dir("generated/uniffi"))
}

androidComponents {
    onVariants { variant ->
        variant.sources.jniLibs?.addGeneratedSourceDirectory(cargoNdk, CargoNdkTask::outputDir)
        variant.sources.kotlin?.addGeneratedSourceDirectory(uniffiBindgen, UniffiBindgenTask::outputDir)
        variant.sources.assets?.addGeneratedSourceDirectory(extensionAssets, ExtensionAssetsTask::outputDir)
    }
}
