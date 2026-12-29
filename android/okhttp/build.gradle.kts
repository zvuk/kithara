import org.w3c.dom.Element

plugins {
    alias(libs.plugins.android.library)
    `maven-publish`
}

group = "com.kithara"
version = rootProject.version

android {
    namespace = "com.kithara.okhttp"
    compileSdk = libs.versions.compileSdk.get().toInt()

    defaultConfig {
        minSdk = libs.versions.minSdk.get().toInt()
    }

    buildFeatures {
        buildConfig = false
    }

    publishing {
        singleVariant("release") {
            withSourcesJar()
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}

dependencies {
    api(project(":lib"))
    // Only API that OkHttp 4.12 and 5.x share; a host resolves its own version.
    api(libs.okhttp)

    testImplementation(libs.junit4)
}

afterEvaluate {
    publishing.publications.create<MavenPublication>("release") {
        artifactId = "kithara-okhttp"
        from(components["release"])
        pom.withXml {
            val entries = asElement().getElementsByTagName("dependency")
            val core = (0 until entries.length).map { entries.item(it) as Element }.single {
                it.getElementsByTagName("groupId").item(0).textContent == "com.kithara" &&
                    it.getElementsByTagName("artifactId").item(0).textContent == "kithara"
            }
            val type = core.getElementsByTagName("type").item(0) ?: core.insertBefore(
                core.ownerDocument.createElementNS(core.namespaceURI, "type"),
                core.getElementsByTagName("scope").item(0),
            )
            type.textContent = "aar"
        }
    }
}
