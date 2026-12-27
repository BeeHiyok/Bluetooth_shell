import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

// ---------------------------------------------------------------------------
// 版本号：单一来源是 cargo 工作区 Cargo.toml 的 [workspace.package] version。
// Windows 服务端也从同一个地方读，所以同一版本的两端一定对得上。
// 规则见 docs/VERSIONING.md（x 大版本 / y 中版本 / z 修复版本）。
// ---------------------------------------------------------------------------
val projectVersion: String = run {
    val manifest = rootProject.projectDir.parentFile.resolve("Cargo.toml")
    val text = manifest.readText()
    val section = text.substringAfter("[workspace.package]", "")
    require(section.isNotEmpty()) { "Cargo.toml 里没有 [workspace.package] 段" }
    Regex("""version\s*=\s*"([^"]+)"""")
        .find(section)?.groupValues?.get(1)
        ?: error("从 $manifest 读不到版本号")
}

/** Android 要求 versionCode 是递增整数，这里由 x.y.z 推出来。 */
val projectVersionCode: Int = projectVersion.split('.').let { parts ->
    require(parts.size == 3) { "版本号必须是 x.y.z 形式，现在是 '$projectVersion'" }
    parts[0].toInt() * 10000 + parts[1].toInt() * 100 + parts[2].toInt()
}

android {
    namespace = "com.bshell.sender"
    compileSdk = 34

    defaultConfig {
        applicationId = "com.bshell.sender"
        minSdk = 26
        targetSdk = 34
        versionCode = projectVersionCode
        versionName = projectVersion
        ndk {
            // Only the ABI whose Rust standard library is installed locally.
            // Add "armeabi-v7a" / "x86_64" once those targets are installed too.
            abiFilters += listOf("arm64-v8a")
        }
    }

    // Declared before buildTypes: the Kotlin DSL evaluates these blocks in
    // order, and buildTypes references this config by name.
    signingConfigs {
        create("localDebug") {
            storeFile = file("debug.keystore")
            storePassword = "android"
            keyAlias = "androiddebugkey"
            keyPassword = "android"
        }
    }

    buildTypes {
        debug {
            // AGP would otherwise put the debug keystore in %USERPROFILE%\.android,
            // which is outside this workspace and cannot be written here. The
            // keystore next to this file was generated with keytool; see
            // docs/ANDROID.md.
            signingConfig = signingConfigs.getByName("localDebug")
        }
        release {
            isMinifyEnabled = false
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    kotlinOptions {
        jvmTarget = "17"
    }

    buildFeatures {
        viewBinding = true
    }
}

// ---------------------------------------------------------------------------
// Rust core
//
// `bshell-android` is a cdylib in the cargo workspace one level up. It is built
// here and dropped into jniLibs so the APK packages it like any other native
// library.
// ---------------------------------------------------------------------------

val cargoWorkspace = rootProject.projectDir.parentFile
val rustTarget = "aarch64-linux-android"
val abiDir = "arm64-v8a"

val cargoBin: String = sequenceOf(
    System.getenv("CARGO"),
    File(System.getProperty("user.home"), ".cargo/bin/cargo.exe").absolutePath,
    File(System.getProperty("user.home"), ".cargo/bin/cargo").absolutePath,
    "cargo"
).firstOrNull { it != null && (it == "cargo" || File(it).exists()) } ?: "cargo"

val buildRustCore by tasks.registering(Exec::class) {
    description = "Builds the Rust protocol core for Android"
    group = "build"

    workingDir = cargoWorkspace
    commandLine(
        cargoBin, "build",
        "-p", "bshell-android",
        "--target", rustTarget,
        "--release"
    )

    // Re-run when any Rust source or manifest changes.
    inputs.dir(File(cargoWorkspace, "crates/bshell-proto"))
    inputs.dir(File(cargoWorkspace, "crates/bshell-android"))
    inputs.file(File(cargoWorkspace, "Cargo.toml"))
    inputs.file(File(cargoWorkspace, ".cargo/config.toml"))
    outputs.file(File(cargoWorkspace, "target/$rustTarget/release/libbshell_android.so"))
}

val copyRustCore by tasks.registering(Copy::class) {
    description = "Copies libbshell_android.so into jniLibs"
    group = "build"

    dependsOn(buildRustCore)
    from(File(cargoWorkspace, "target/$rustTarget/release/libbshell_android.so"))
    into(layout.projectDirectory.dir("src/main/jniLibs/$abiDir"))
}

tasks.named("preBuild") {
    dependsOn(copyRustCore)
}
