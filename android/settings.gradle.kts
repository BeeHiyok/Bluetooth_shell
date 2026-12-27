// Gradle settings for the Bluetooth shell Android apps.
//
// :app    — 命令发送端（客户端）
// :server — 命令执行端（服务端，支持 root）
//
// The Rust cores are built by cargo and copied into jniLibs by each module's
// build.gradle.kts; see docs/ANDROID.md for the toolchain layout this expects.

pluginManagement {
    repositories {
        google()
        mavenCentral()
        gradlePluginPortal()
    }
}

dependencyResolutionManagement {
    repositoriesMode.set(RepositoriesMode.FAIL_ON_PROJECT_REPOS)
    repositories {
        google()
        mavenCentral()
    }
}

rootProject.name = "BluetoothShell"
include(":app")
include(":server")
