import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    id("com.android.application")
    // AGP 9 起 Kotlin 支持内置，**不能**再挂 org.jetbrains.kotlin.android（挂了会直接报
    // "no longer required since AGP 9.0"，实测）。但 Compose 编译器插件仍要显式挂。
    id("org.jetbrains.kotlin.plugin.compose")
}

// ---------------------------------------------------------------------------
// 版本号
//
// 单一来源和原版一致：cargo 工作区 Cargo.toml 的 [workspace.package] version。
// 但 -m 后缀**只**落在 Android 的 versionName 和 APK 文件名上：
//   Cargo.toml 必须保持纯 x.y.z —— versionCode 要按数字推，scripts/version.ps1 也按
//   x.y.z 校验。把 "1.43.17-m" 写进 Cargo.toml 会让这两处一起崩（确认过解析逻辑）。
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

/** Android 要求 versionCode 是递增整数，由 x.y.z 推出来；-m 不参与。 */
val projectVersionCode: Int = projectVersion.split('.').let { parts ->
    require(parts.size == 3) { "版本号必须是 x.y.z 形式，现在是 '$projectVersion'" }
    parts[0].toInt() * 10000 + parts[1].toInt() * 100 + parts[2].toInt()
}

/** -m 后缀：只用于显示与产物名，绝不写回 Cargo.toml。 */
val miuixSuffix = "-m"

/** cargo 工作区（= bsh_miuix 根）：Rust 核心和复用的安卓源码都在它下面。 */
val cargoWorkspace = rootProject.projectDir.parentFile

// ---------------------------------------------------------------------------
// 复用原客户端的「非界面」源码
//
// 要复用 TerminalView / ShellLink / ShellTransport / EventCodec / BshNative 这五个文件
// （约 1200 行，终端模拟器和会话状态机，一行都不用重写），但必须排除原版 MainActivity.kt
// —— 它是 View/XML + ViewBinding 那套界面，-m 版由 Compose 顶掉。
//
// 为什么不是直接 srcDir 指过去然后 exclude：AGP 9 的两层 API 都**没有**按文件过滤的能力
// （javap 查过 gradle-api-9.4.1.jar）：
//   AndroidSourceDirectorySet  只有 srcDir / directories / srcDirs / setSrcDirs
//   SourceDirectories.Flat     只有 addStaticSourceDirectory / addGeneratedSourceDirectory
// 所以用 Gradle 自己的 Sync（CopySpec 的 exclude 是 Gradle API，没被弃用）同步一份到
// 模块下的 shared-src/，单一来源仍然是 bsh_miuix/android/app/src/main/java。
// ---------------------------------------------------------------------------
val sharedClientSrcDir = layout.projectDirectory.dir("shared-src")

val syncSharedClientSources = tasks.register<Sync>("syncSharedClientSources") {
    description = "同步原客户端的非界面 Kotlin 源码（排除 View/XML 版 MainActivity 与自研终端）"
    group = "build"

    from(File(cargoWorkspace, "android/app/src/main/java")) {
        exclude("**/com/bshell/sender/MainActivity.kt")
        // ★ 自研终端视图不再进 -m 客户端（第 132 轮）：终端改用 Termux 的
        //   terminal-view / terminal-emulator，接线在 miuix/term/MiuixTerminal.kt。
        //   原版（View+XML）那个客户端仍然用自己那份，见 android/app 与
        //   scripts/build-android.ps1 —— 这里只影响 -m 客户端的同步范围。
        exclude("**/com/bshell/sender/TerminalView.kt")
    }
    into(sharedClientSrcDir)
}

// ---------------------------------------------------------------------------
// 许可与声明文件随 APK 分发（LICENSE / NOTICE.md）
//
// "随分发保留版权与许可声明"是 MIT 的硬要求，因此这两个文件必须真的进 APK，不能只躺在仓库里。
// 为什么复制而不是在 assets 下手抄一份：两份内容必然漂移；单一来源仍然是仓库根的
// LICENSE / NOTICE.md，构建时复制到 build/legal-assets 再并进资源集合。
// ---------------------------------------------------------------------------
val legalAssetsDir = layout.buildDirectory.dir("legal-assets")

val copyLegalNotices = tasks.register<Copy>("copyLegalNotices") {
    description = "把 LICENSE、NOTICE.md 与第三方许可副本复制进 APK 的 assets/legal"
    group = "build"

    // licenses/Apache-2.0.txt 也随包 —— Termux 的 terminal-emulator / terminal-view
    // 是 Apache-2.0，许可副本必须随分发提供（见 NOTICE.md 第三节）。
    from(cargoWorkspace) { include("LICENSE", "NOTICE.md", "licenses/Apache-2.0.txt") }
    into(legalAssetsDir)
}

android {
    // namespace 必须和原版一致：复用的 TerminalView / ShellLink 里写的是 R.string.xxx，
    // 而 R 的包名由 namespace 决定。装机身份靠 applicationId，那个才分开。
    namespace = "com.bshell.sender"

    // MIUIX 0.8.8 自己的 AAR 里写着 minCompileSdk=36（读它的 aar-metadata 得来，不是猜的）。
    compileSdk = 36

    sourceSets {
        getByName("main") {
            // 用法必须是 directories（AGP 9 的新 API）。旧的 srcDir/srcDirs 在
            // Gradle 9.8 的 Kotlin DSL 里是**编译错误**而不是警告，实测报
            // "'fun srcDir(...)' is deprecated. Use `directories` mutable set instead."
            kotlin.directories.add(sharedClientSrcDir.asFile.absolutePath)
            // TerminalView 用 menu_* / key_paste，ShellLink 用 reason_* —— 都是 R.string，
            // 所以原版 res 必须一起带上（中英各一份）。资源合并只按名字冲突，不会覆盖原版。
            res.directories.add("../../android/app/src/main/res")
            // 许可与声明（LICENSE / NOTICE.md）：由 copyLegalNotices 复制到 build/legal-assets 后并进来。
            assets.directories.add(legalAssetsDir.get().asFile.absolutePath)
        }
    }

    defaultConfig {
        // 和原版**不同**的 applicationId：两个版本能同时装在手机上对比，互不覆盖。
        applicationId = "com.bshell.sender.miuix"
        minSdk = 26
        targetSdk = 36
        versionCode = projectVersionCode
        versionName = "$projectVersion$miuixSuffix"
        ndk {
            // 本地只装了 aarch64 的 Rust 标准库（见 .tools/TOOLCHAIN.md）。
            abiFilters += listOf("arm64-v8a")
        }
    }

    // 声明在 buildTypes 之前：Kotlin DSL 按顺序求值，buildTypes 要按名字引用它。
    signingConfigs {
        create("localDebug") {
            // 复用分叉版里那份 keystore；%USERPROFILE%\.android 在工作区外，
            // 这台机器写不了（原版踩过，见 docs/ANDROID.md）。
            storeFile = file("../../android/app/debug.keystore")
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
            // 和原版一样先不开混淆：MIUIX 是 Compose，R8 规则要单独验证过再开。
            isMinifyEnabled = false
            signingConfig = signingConfigs.getByName("localDebug")
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    buildFeatures {
        compose = true
    }
}

// AGP 9 里 android.kotlinOptions 已移除，改成顶层 kotlin { compilerOptions }（迁移清单明确要求）。
kotlin {
    compilerOptions {
        jvmTarget.set(JvmTarget.JVM_17)
    }
}

dependencies {
    // MIUIX：小米那套设计语言的开源 Compose 实现，Apache-2.0。
    // 0.8.8 是 Maven Central 上的最新**稳定版**（0.9.x 目前还是 rc）。
    implementation("top.yukonga.miuix.kmp:miuix:0.8.8")
    implementation("top.yukonga.miuix.kmp:miuix-icons:0.8.8")

    // Compose 运行时由 MIUIX 传递带入（androidx.compose.* 1.10.5），这里只补它没带的：
    // ComponentActivity + setContent。
    implementation("androidx.activity:activity-compose:1.13.0")

    // ★ 终端仿真与渲染**直接用 Termux 的代码**（第 132 轮）：
    //   termux-view → termux-emulator（上游 terminal-view / terminal-emulator，Apache-2.0）
    //   来源、许可与修改声明见仓库根 NOTICE.md 第三节与两个模块各自的 README-UPSTREAM.md。
    //   为什么要换掉自研的那份：缩放重排一直是补丁摞补丁（§30–§35），
    //   而上游的 TerminalBuffer.resize() 是成熟实现。
    implementation(project(":termux-view"))

    testImplementation("junit:junit:4.13.2")
}

// 同步出来的源码要参与 Kotlin 编译，所以编译任务必须先跑同步。
// AGP 9 内置 Kotlin 的编译任务名以 Kotlin 结尾（compileDebugKotlin 等）。
tasks.matching { it.name.startsWith("compile") && it.name.endsWith("Kotlin") }
    .configureEach { dependsOn(syncSharedClientSources) }

// ---------------------------------------------------------------------------
// Rust 核心
//
// bshell-android 是 cargo 工作区里的 cdylib，在这里编出来塞进 jniLibs，
// 让 APK 像普通原生库一样打包。复用原版那套做法（含 .cargo/config.toml 里的
// clang/sysroot 指向，那个文件已经指向 C:\tools 下的 NDK）。
// 注意用 tasks.register<T>(...) 而不是 `by tasks.registering`：后者在 Gradle 9.6+
// 已弃用，而 Gradle 9.8 的 Kotlin DSL 把这类弃用当错误。
// ---------------------------------------------------------------------------

val rustTarget = "aarch64-linux-android"
val abiDir = "arm64-v8a"

val cargoBin: String = sequenceOf(
    System.getenv("CARGO"),
    File(System.getProperty("user.home"), ".cargo/bin/cargo.exe").absolutePath,
    File(System.getProperty("user.home"), ".cargo/bin/cargo").absolutePath,
    "cargo"
).firstOrNull { it != null && (it == "cargo" || File(it).exists()) } ?: "cargo"

val buildRustCore = tasks.register<Exec>("buildRustCore") {
    description = "Builds the Rust protocol core for Android"
    group = "build"

    workingDir = cargoWorkspace
    commandLine(cargoBin, "build", "-p", "bshell-android", "--target", rustTarget, "--release")

    inputs.dir(File(cargoWorkspace, "crates/bshell-proto"))
    inputs.dir(File(cargoWorkspace, "crates/bshell-android"))
    inputs.file(File(cargoWorkspace, "Cargo.toml"))
    inputs.file(File(cargoWorkspace, ".cargo/config.toml"))
    outputs.file(File(cargoWorkspace, "target/$rustTarget/release/libbshell_android.so"))
}

val copyRustCore = tasks.register<Copy>("copyRustCore") {
    description = "Copies libbshell_android.so into jniLibs"
    group = "build"

    dependsOn(buildRustCore)
    from(File(cargoWorkspace, "target/$rustTarget/release/libbshell_android.so"))
    into(layout.projectDirectory.dir("src/main/jniLibs/$abiDir"))
}

tasks.named("preBuild") {
    dependsOn(copyRustCore)
    dependsOn(copyLegalNotices)
}
