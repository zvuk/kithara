plugins {
    alias(libs.plugins.android.application)
}

android {
    namespace = "com.kithara.maven.test"
    compileSdk = libs.versions.compileSdk.get().toInt()
    defaultConfig {
        minSdk = libs.versions.minSdk.get().toInt()
        targetSdk = libs.versions.targetSdk.get().toInt()
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}

val sdkVersion = providers.gradleProperty("sdkVersion").get()

dependencies {
    debugImplementation("com.kithara:kithara:$sdkVersion")
    releaseImplementation("com.kithara:kithara-okhttp:$sdkVersion")
}

tasks.register("checkCoreRuntime") {
    val coreRuntime = configurations.named("debugRuntimeClasspath")
    doLast {
        val leaked = coreRuntime.get().incoming.resolutionResult.allComponents
            .mapNotNull { it.moduleVersion }
            .filter { it.group in setOf("com.squareup.okhttp3", "androidx.media3") }
        check(leaked.isEmpty()) { "Unexpected core dependencies: $leaked" }
    }
}
