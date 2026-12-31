import subprocess
import tempfile
import tomllib
import xml.etree.ElementTree as ET
from pathlib import Path
from zipfile import ZipFile


ANDROID = Path(__file__).resolve().parents[1]
VERSION = tomllib.loads((ANDROID.parent / "Cargo.toml").read_text())["workspace"]["package"]["version"]
CORE_LIBRARIES = ("libkithara_ffi.so", "libc++_shared.so")


def check_native_libraries(archive, directory, libraries):
    for abi in ("arm64-v8a", "x86_64"):
        for library in libraries:
            archive.getinfo(f"{directory}/{abi}/{library}")


def check_publication(repository, artifact, required):
    directory = repository / "com/kithara" / artifact / VERSION
    stem = f"{artifact}-{VERSION}"
    pom = ET.parse(directory / f"{stem}.pom")
    for field, value in {
        "groupId": "com.kithara",
        "artifactId": artifact,
        "version": VERSION,
        "packaging": "aar",
    }.items():
        if pom.findtext(f"{{*}}{field}") != value:
            raise ValueError(f"{artifact} must have {field}={value}")

    dependencies = {}
    for dep in pom.findall("{*}dependencies/{*}dependency"):
        key = (dep.findtext("{*}groupId"), dep.findtext("{*}artifactId"))
        if key == ("org.jetbrains.kotlin", "kotlin-stdlib"):
            continue
        version = dep.findtext("{*}version")
        if not version or not version.strip() or key in dependencies:
            raise ValueError(f"{artifact} needs one version for {key}")
        if key == ("com.kithara", "kithara") and version != VERSION:
            raise ValueError(f"{artifact} requires core {VERSION}, found {version}")
        dependencies[key] = (dep.findtext("{*}scope", "compile"), dep.findtext("{*}type", "jar"))
    if dependencies != required:
        raise ValueError(f"{artifact} dependencies: {dependencies}, expected {required}")

    with ZipFile(directory / f"{stem}-sources.jar") as sources:
        if not any(path.endswith(".kt") for path in sources.namelist()):
            raise ValueError(f"{artifact} has no Kotlin sources")
    with ZipFile(directory / f"{stem}.aar") as aar:
        aar.getinfo("classes.jar")
        coordinate = aar.read("META-INF/kithara/coordinate").decode().strip()
        if coordinate != f"com.kithara:{artifact}:{VERSION}":
            raise ValueError(f"{artifact} has the wrong Maven coordinate: {coordinate}")
        if artifact == "kithara":
            check_native_libraries(aar, "jni", CORE_LIBRARIES)


def main():
    with tempfile.TemporaryDirectory() as repo:
        gradle = [ANDROID / "gradlew", f"-Dmaven.repo.local={repo}"]
        subprocess.run(
            [*gradle, ":lib:publishToMavenLocal", ":okhttp:publishToMavenLocal"],
            cwd=ANDROID,
            check=True,
        )
        check_publication(Path(repo), "kithara", {
            ("net.java.dev.jna", "jna"): ("runtime", "aar"),
            ("org.jetbrains.kotlinx", "kotlinx-coroutines-core"): ("compile", "jar"),
            ("androidx.annotation", "annotation"): ("runtime", "jar"),
        })
        check_publication(Path(repo), "kithara-okhttp", {
            ("com.kithara", "kithara"): ("compile", "aar"),
            ("com.squareup.okhttp3", "okhttp"): ("compile", "jar"),
        })
        consumer = ANDROID / "maven-test"
        subprocess.run(
            [*gradle, f"-PsdkVersion={VERSION}", "checkCoreRuntime", "assembleDebug", "assembleRelease"],
            cwd=consumer,
            check=True,
        )
        for variant in ("debug", "release"):
            apk, = (consumer / "build/outputs/apk" / variant).glob("*.apk")
            with ZipFile(apk) as package:
                check_native_libraries(package, "lib", (*CORE_LIBRARIES, "libjnidispatch.so"))


if __name__ == "__main__":
    main()
