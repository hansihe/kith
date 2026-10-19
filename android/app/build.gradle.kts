import java.io.ByteArrayOutputStream
import javax.inject.Inject

plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.kotlin.compose)
}

// ABIs to build the Rust library for: devices and the emulator.
val rustAbis = listOf("arm64-v8a", "x86_64")
val cargoWorkspace: Directory = rootProject.layout.projectDirectory.dir("..")

// cargo from PATH (cargo-ndk as its subcommand), else rustup's ~/.cargo/bin;
// -Pkith.cargo=/path/to/cargo overrides both.
val cargoCommand: String = providers.gradleProperty("kith.cargo").orNull
    ?: if (System.getenv("PATH").orEmpty().split(File.pathSeparator).any { File(it, "cargo").canExecute() }) {
        "cargo"
    } else {
        File(System.getenv("CARGO_HOME") ?: "${System.getProperty("user.home")}/.cargo", "bin/cargo").path
    }

// Release signing (docs/releasing.md): environment variables, or Gradle
// properties of the same names. Without them assembleRelease builds an
// unsigned APK.
fun signingValue(name: String): String? =
    (providers.environmentVariable(name).orNull ?: providers.gradleProperty(name).orNull)?.takeIf { it.isNotEmpty() }
val releaseKeystore = signingValue("KITH_KEYSTORE")

android {
    namespace = "com.bukholm.kith"
    // Pinned: SDK components come read-only from flake.nix, so AGP mustn't
    // want its defaults. Without Nix, AGP finds (or downloads) these in the
    // SDK from ANDROID_HOME or local.properties.
    // GeckoView 158 requires compileSdk 37.2.
    compileSdk {
        version = release(37) { minorApiLevel = 2 }
    }
    buildToolsVersion = "37.0.0"
    ndkVersion = "29.0.14206865"

    defaultConfig {
        applicationId = "com.bukholm.kith"
        minSdk = 26
        targetSdk = 36
        versionCode = 1
        versionName = "0.1.0"
        ndk { abiFilters += rustAbis }
    }

    signingConfigs {
        if (releaseKeystore != null) {
            create("release") {
                fun required(name: String) =
                    signingValue(name) ?: throw GradleException("KITH_KEYSTORE is set but $name isn't")
                storeFile = file(releaseKeystore)
                storePassword = required("KITH_KEYSTORE_PASSWORD")
                keyAlias = required("KITH_KEY_ALIAS")
                keyPassword = required("KITH_KEY_PASSWORD")
                // minSdk 26: no need for the v1 (JAR) scheme.
                enableV1Signing = false
                enableV2Signing = true
                enableV3Signing = true
            }
        }
    }

    buildTypes {
        release {
            signingConfig = signingConfigs.findByName("release")
        }
    }

    // Google's encrypted dependency report: opaque to anyone else (F-Droid
    // rejects it), and not needed outside the Play Store.
    dependenciesInfo {
        includeInApk = false
        includeInBundle = false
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
 *
 * The library must not depend on where things are (reproducible builds,
 * scripts/check-reproducible.sh): panic locations and the like hold source
 * paths, so the checkout, CARGO_HOME, the target dir and the toolchain's
 * rust-src are remapped to fixed names.
 */
abstract class CargoNdkTask @Inject constructor(private val exec: ExecOperations) : DefaultTask() {
    @get:Input abstract val abis: ListProperty<String>
    @get:Input abstract val cargo: Property<String>
    @get:Internal abstract val workspaceDir: DirectoryProperty
    /** The NDK AGP picked from ndkVersion, for cargo-ndk. */
    @get:Internal abstract val ndkDir: DirectoryProperty
    @get:OutputDirectory abstract val outputDir: DirectoryProperty

    @TaskAction
    fun build() {
        val workspace = workspaceDir.get().asFile
        exec.exec {
            workingDir = workspace
            environment("ANDROID_NDK_HOME", ndkDir.get().asFile.path)
            // Replaces any RUSTFLAGS: the build shouldn't depend on them either.
            environment("CARGO_ENCODED_RUSTFLAGS", remapFlags(workspace).joinToString("\u001f"))
            commandLine(
                listOf(cargo.get(), "ndk") +
                    abis.get().flatMap { listOf("-t", it) } +
                    listOf("-o", outputDir.get().asFile.path, "build", "--release", "-p", "tunnel-ffi"),
            )
        }
        outputDir.get().asFile.walk()
            .filter { it.isFile && it.name != "libtunnel_ffi.so" }
            .forEach { it.delete() }
    }

    private fun remapFlags(workspace: File): List<String> {
        // The rustc cargo will run (rustup reads rust-toolchain.toml in the
        // workspace). Its rust-src gets the name it has in the prebuilt std.
        val cargoFile = File(cargo.get())
        val rustc = System.getenv("RUSTC")
            ?: if (cargoFile.isAbsolute) File(cargoFile.parentFile, "rustc").path else "rustc"
        val sysroot = run(workspace, rustc, "--print", "sysroot").trim()
        val commit = run(workspace, rustc, "-vV").lineSequence()
            .first { it.startsWith("commit-hash: ") }.removePrefix("commit-hash: ").trim()
        val home = System.getProperty("user.home")
        val cargoHome = System.getenv("CARGO_HOME") ?: "$home/.cargo"
        // Later flags win where prefixes overlap (a target dir in the checkout).
        val remaps = listOfNotNull(
            workspace.path to "/kith",
            cargoHome to "/cargo",
            System.getenv("CARGO_TARGET_DIR")?.let { workspace.resolve(it).path to "/target" },
            "$sysroot/lib/rustlib/src/rust" to "/rustc/$commit",
        )
        return remaps.flatMap { (from, to) ->
            // Both spellings where symlinks are involved (/tmp on macOS).
            listOf(from, File(from).canonicalPath).distinct().map { "--remap-path-prefix=$it=$to" }
        }
    }

    private fun run(dir: File, vararg command: String): String {
        val out = ByteArrayOutputStream()
        exec.exec {
            workingDir = dir
            commandLine(*command)
            standardOutput = out
        }
        return out.toString()
    }
}

/** Generates the Kotlin bindings from the built library's uniffi metadata. */
abstract class UniffiBindgenTask @Inject constructor(private val exec: ExecOperations) : DefaultTask() {
    @get:InputDirectory abstract val jniLibs: DirectoryProperty
    @get:Input abstract val cargo: Property<String>
    @get:Internal abstract val workspaceDir: DirectoryProperty
    @get:OutputDirectory abstract val outputDir: DirectoryProperty

    @TaskAction
    fun generate() {
        val library = jniLibs.get().asFile.walk().first { it.name == "libtunnel_ffi.so" }
        exec.exec {
            workingDir = workspaceDir.get().asFile
            commandLine(
                cargo.get(), "run", "-q", "-p", "uniffi-bindgen", "--",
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
    cargo.set(cargoCommand)
    workspaceDir.set(cargoWorkspace)
    ndkDir.set(androidComponents.sdkComponents.ndkDirectory)
    outputDir.set(layout.buildDirectory.dir("rust/jniLibs"))
    // Cargo does its own incremental builds; always let it decide.
    outputs.upToDateWhen { false }
}

val uniffiBindgen = tasks.register<UniffiBindgenTask>("uniffiBindgen") {
    jniLibs.set(cargoNdk.flatMap { it.outputDir })
    cargo.set(cargoCommand)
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
