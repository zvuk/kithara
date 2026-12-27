plugins {
    alias(libs.plugins.android.application) apply false
    alias(libs.plugins.android.library) apply false
    alias(libs.plugins.kotlin.compose) apply false
    alias(libs.plugins.dokka) apply false
}

val workspaceManifest = layout.projectDirectory.file("../Cargo.toml")
val versionLine = Regex("""version\s*=\s*"([^"]+)"\s*""")
version = providers.fileContents(workspaceManifest).asText.get()
    .lineSequence()
    .map { it.substringBefore('#').trim() }
    .dropWhile { it != "[workspace.package]" }
    .drop(1)
    .takeWhile { !it.startsWith('[') }
    .mapNotNull { versionLine.matchEntire(it)?.groupValues?.get(1) }
    .singleOrNull() ?: error("Expected one [workspace.package] version in $workspaceManifest")

val pinsFile = rootProject.projectDir.parentFile.resolve(".config/ci-pins.toml")
extra["kitharaNdkVersion"] = pinsFile.readLines()
    .firstOrNull { it.startsWith("android_ndk_version") }
    ?.substringAfter('"')
    ?.substringBefore('"')
    ?: error("android_ndk_version is missing from $pinsFile")
