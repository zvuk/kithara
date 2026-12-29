import org.gradle.api.publish.PublishingExtension
import org.gradle.api.publish.maven.MavenPublication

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

val sdkModules = listOf(project(":lib"), project(":okhttp"))

fun Project.sdkCoordinate(): String {
    val publications = extensions.getByType<PublishingExtension>().publications
    val release = publications.withType<MavenPublication>().getByName("release")
    return "${release.groupId}:${release.artifactId}:${release.version}"
}

for (library in sdkModules) {
    val metadata = library.tasks.register("writeSdkCoordinate") {
        val coordinate = library.sdkCoordinate()
        val file = library.layout.buildDirectory.file("generated/maven/coordinate").get().asFile
        inputs.property("coordinate", coordinate)
        outputs.file(file)
        doLast {
            file.writeText("$coordinate\n")
        }
    }
    library.tasks.withType<Zip>().configureEach {
        if (name == "bundleReleaseAar") {
            from(metadata) { into("META-INF/kithara") }
        }
    }
}

tasks.register("sdkPublicationVersions") {
    val coordinates = sdkModules.map { it.sdkCoordinate() }
    doLast {
        coordinates.forEach { logger.quiet(it) }
    }
}

val pinsFile = rootProject.projectDir.parentFile.resolve(".config/ci-pins.toml")
extra["kitharaNdkVersion"] = pinsFile.readLines()
    .firstOrNull { it.startsWith("android_ndk_version") }
    ?.substringAfter('"')
    ?.substringBefore('"')
    ?: error("android_ndk_version is missing from $pinsFile")
