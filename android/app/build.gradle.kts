import groovy.json.JsonOutput
import java.io.ByteArrayOutputStream
import javax.inject.Inject
import javax.xml.parsers.DocumentBuilderFactory
import org.gradle.api.artifacts.component.ModuleComponentIdentifier
import org.gradle.api.artifacts.result.ResolvedArtifactResult
import org.gradle.maven.MavenModule
import org.gradle.maven.MavenPomArtifact
import org.w3c.dom.Element

plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.kotlin.compose)
    alias(libs.plugins.roborazzi)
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

    // JVM unit tests (src/test). Plain tests: Android's classes are stubs,
    // and with this their methods do nothing instead of throwing (Log,
    // say), so code under test takes plain values (strings, org.json).
    // Screen tests run under Robolectric, which needs the resources.
    testOptions {
        unitTests.isReturnDefaultValues = true
        unitTests.isIncludeAndroidResources = true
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
    implementation(libs.androidx.work.runtime)

    testImplementation(libs.junit)
    // The real org.json: Android's is a stub on the JVM.
    testImplementation(libs.json)
    testImplementation(libs.kotlinx.coroutines.test)
    testImplementation(libs.robolectric)
    testImplementation(platform(libs.androidx.compose.bom))
    testImplementation(libs.androidx.compose.ui.test.junit4)
    testImplementation(libs.roborazzi)
    testImplementation(libs.roborazzi.compose)
    // The empty activity Compose's test rule starts: debug builds only.
    debugImplementation(libs.androidx.compose.ui.test.manifest)
}

// Screen tests' screenshots, kept with the tests: `./gradlew
// recordRoborazziDebug` writes them, verifyRoborazziDebug compares.
roborazzi {
    outputDir.set(file("src/test/screenshots"))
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

/**
 * Lists the release APK's Maven dependencies for scripts/update-licenses.sh,
 * which writes the app's licence notices (assets/licenses/) from it: each
 * artifact's coordinates and file, and its POM's name, URL, licences
 * (from the parent POMs if it has none of its own) and source repository.
 * Not part of the build.
 */
tasks.register("licenseReport") {
    notCompatibleWithConfigurationCache("resolves POMs as it runs")
    val output = layout.buildDirectory.file("licenses/maven.json")
    val classpath = configurations.named("releaseRuntimeClasspath")
    val handler = dependencies
    outputs.file(output)
    outputs.upToDateWhen { false }
    doLast {
        fun pom(group: String, module: String, version: String): Element? {
            val file = handler.createArtifactResolutionQuery()
                .forModule(group, module, version)
                .withArtifacts(MavenModule::class.java, MavenPomArtifact::class.java)
                .execute().resolvedComponents
                .flatMap { it.getArtifacts(MavenPomArtifact::class.java) }
                .filterIsInstance<ResolvedArtifactResult>()
                .firstOrNull()?.file ?: return null
            return DocumentBuilderFactory.newInstance().newDocumentBuilder().parse(file).documentElement
        }
        fun Element.children(name: String): List<Element> =
            (0 until childNodes.length).map { childNodes.item(it) }.filterIsInstance<Element>().filter { it.tagName == name }
        fun Element.text(name: String): String? =
            children(name).firstOrNull()?.textContent?.trim()?.takeIf { it.isNotEmpty() }
        fun licenses(project: Element): List<Map<String, String?>> {
            val own = project.children("licenses").flatMap { it.children("license") }
                .map { mapOf("name" to it.text("name"), "url" to it.text("url")) }
            if (own.isNotEmpty()) return own
            val parent = project.children("parent").firstOrNull() ?: return emptyList()
            return pom(parent.text("groupId")!!, parent.text("artifactId")!!, parent.text("version")!!)
                ?.let(::licenses).orEmpty()
        }
        val entries = classpath.get().incoming.artifacts.artifacts.mapNotNull { artifact ->
            val id = artifact.id.componentIdentifier as? ModuleComponentIdentifier ?: return@mapNotNull null
            val project = pom(id.group, id.module, id.version)
            mapOf(
                "group" to id.group,
                "module" to id.module,
                "version" to id.version,
                "file" to artifact.file.path,
                "name" to project?.text("name"),
                "url" to project?.text("url"),
                "scm" to project?.children("scm")?.firstOrNull()?.text("url"),
                "licenses" to project?.let(::licenses).orEmpty(),
            )
        }.distinct().sortedBy { "${it["group"]}:${it["module"]}:${it["file"]}" }
        output.get().asFile.run {
            parentFile.mkdirs()
            writeText(JsonOutput.prettyPrint(JsonOutput.toJson(entries)) + "\n")
        }
    }
}
