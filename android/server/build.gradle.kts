import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

// ---------------------------------------------------------------------------
// 版本号：和 :app 一样，单一来源是 cargo 工作区 Cargo.toml 的
// [workspace.package] version，所以同一版本的两端永远对得上。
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

val projectVersionCode: Int = projectVersion.split('.').let { parts ->
    require(parts.size == 3) { "版本号必须是 x.y.z 形式，现在是 '$projectVersion'" }
    parts[0].toInt() * 10000 + parts[1].toInt() * 100 + parts[2].toInt()
}

android {
    namespace = "com.bshell.server"
    compileSdk = 34

    defaultConfig {
        applicationId = "com.bshell.server"
        minSdk = 26
        targetSdk = 34
        versionCode = projectVersionCode
        versionName = projectVersion
        ndk {
            abiFilters += listOf("arm64-v8a")
        }
    }

    // 和 :app 共用同一把调试签名，避免去写 %USERPROFILE%\.android。
    signingConfigs {
        create("localDebug") {
            storeFile = file("../app/debug.keystore")
            storePassword = "android"
            keyAlias = "androiddebugkey"
            keyPassword = "android"
        }
    }

    buildTypes {
        debug {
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

    // rish 和它的 dex 是**当 native 库**打包进来的（见 jniLibs/arm64-v8a）。
    // 安卓只允许 App 执行 APK 的 lib/<abi>/ 里的文件，所以只能走这条路。
    packaging {
        jniLibs {
            // 这两份不是真的 ELF：一份是 shell 脚本、一份是 dex。
            // 让 AGP 别去 strip 它们——strip 会把内容改坏。
            keepDebugSymbols += listOf("**/librish.so", "**/librishdex.so")
            // **必须解压出来**。默认（useLegacyPackaging = false）是把 .so 留在
            // APK 里直接 mmap 加载的，那样 nativeLibraryDir 下根本没有这些文件，
            // 脚本也就无从执行。Shizuku 自己也是 extractNativeLibs="true"。
            useLegacyPackaging = true
        }
    }
}

// ---------------------------------------------------------------------------
// Shizuku
//
// 借 Shizuku 拿到 shell 权限：**不 root 也能以 `shell` 身份执行命令**。
//
// 为什么用官方库而不是自己手写 AIDL：AIDL 的事务号是按方法**声明顺序**
// 自动分配的，只要顺序和版本对不上，调用就会打到别的方法上去——而且不报错，
// 只是静默给出错误结果。这种东西凭记忆重写几乎必错。
//
// 代价：首次构建要联网把依赖拉进 Gradle 缓存。拉过一次就一直留在本地，
// 之后离线构建照常能过。版本号写死（不用 `+`），免得上游发新版把构建结果
// 悄悄改掉。
// ---------------------------------------------------------------------------
dependencies {
    implementation("dev.rikka.shizuku:api:13.1.5")
    implementation("dev.rikka.shizuku:provider:13.1.5")
}

// ---------------------------------------------------------------------------
// Rust 核心：bshell-androidd（执行端）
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
    description = "Builds the Rust execution core for Android"
    group = "build"

    workingDir = cargoWorkspace
    commandLine(
        cargoBin, "build",
        "-p", "bshell-androidd",
        "--target", rustTarget,
        "--release"
    )

    inputs.dir(File(cargoWorkspace, "crates/bshell-proto"))
    inputs.dir(File(cargoWorkspace, "crates/bshell-jni"))
    inputs.dir(File(cargoWorkspace, "crates/bshell-core"))
    inputs.dir(File(cargoWorkspace, "crates/bshell-androidd"))
    inputs.file(File(cargoWorkspace, "Cargo.toml"))
    inputs.file(File(cargoWorkspace, ".cargo/config.toml"))
    outputs.file(File(cargoWorkspace, "target/$rustTarget/release/libbshell_androidd.so"))
}

val copyRustCore by tasks.registering(Copy::class) {
    description = "Copies libbshell_androidd.so into jniLibs"
    group = "build"

    dependsOn(buildRustCore)
    from(File(cargoWorkspace, "target/$rustTarget/release/libbshell_androidd.so"))
    into(layout.projectDirectory.dir("src/main/jniLibs/$abiDir"))
}

tasks.named("preBuild") {
    dependsOn(copyRustCore)
}
