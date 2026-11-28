import com.vanniktech.maven.publish.JavaLibrary
import com.vanniktech.maven.publish.JavadocJar
import com.vanniktech.maven.publish.SourcesJar

plugins {
    java
    id("com.vanniktech.maven.publish") version "0.36.0"
}

java {
    // JDK 17 MSRV.
    toolchain { languageVersion.set(JavaLanguageVersion.of(17)) }
}

repositories {
    // The same mirror as settings.gradle.kts, in the same order for the same
    // reasons: after Maven Central, so it is tried when Maven Central answers
    // "not found", and first with TSTRANS_MAVEN_MIRROR_FIRST=1, which the CI
    // resolve step sets for the attempt after a failed one, and for the rest
    // of the job when that attempt succeeds. A later Gradle call of that job
    // must keep the mirror first: Gradle keeps what it resolved per
    // repository, so with Maven Central first again it asks Maven Central for
    // it. Content is pinned by SHA-256 in gradle/verification-metadata.xml,
    // so the mirror is trusted for availability only.
    val mirrorFirst = System.getenv("TSTRANS_MAVEN_MIRROR_FIRST") == "1"
    if (!mirrorFirst) mavenCentral()
    maven {
        name = "GoogleMavenCentralMirror"
        url = uri("https://maven-central.storage-download.googleapis.com/maven2/")
    }
    if (mirrorFirst) mavenCentral()
}

dependencies {
    testImplementation("org.junit.jupiter:junit-jupiter:5.10.2")
    testRuntimeOnly("org.junit.platform:junit-platform-launcher")
}

// Workspace root is two levels up from bindings/jvm.
val workspaceRoot = layout.projectDirectory.dir("../..").asFile
val resourcesNativeRoot = layout.projectDirectory.dir("src/main/resources/native")

// Triples that MUST be present in the assembled fat JAR (match ci.yml's build
// matrix). macos-x86_64 (Intel) is deferred — see docs/deferred-features.md.
val gatingTriples = listOf("linux-x86_64", "linux-aarch64", "macos-aarch64", "windows-x86_64")

// When set (CI assemble job), skip cargo and stage pre-built libs from this dir
// (expected layout: <dir>/native/<triple>/libtstjni.<ext>). When null (dev),
// build the current platform's cdylib via cargo.
val nativeStagingDir = project.findProperty("nativeStagingDir") as String?

// When true (-PjniTestHooks=true), build the cdylib with the `jni-test-hooks`
// cargo feature so the test-only panic probe symbol is present, and enable the
// @EnabledIfSystemProperty-gated PanicIsolationTest. Default-OFF; the shipped
// JAR is always built probe-free (CI rebuilds without this before staging).
val jniTestHooks: Boolean = (project.findProperty("jniTestHooks") as String?)?.toBoolean() ?: false

// Resolve the running host to the canonical <os>-<arch> triple that
// NativeLoader.triple() produces at runtime. MUST stay in sync with
// NativeLoader.triple() — any os/arch normalization change there must be
// mirrored here, or dev-mode staging puts the lib in the wrong dir and tests
// fail with UnsatisfiedLinkError.
fun currentTriple(): String {
    val os = System.getProperty("os.name").lowercase()
    val arch = System.getProperty("os.arch").lowercase()
    val o = when {
        os.contains("win") -> "windows"
        os.contains("mac") || os.contains("darwin") -> "macos"
        else -> "linux"
    }
    val a = when (arch) {
        "amd64", "x86_64" -> "x86_64"
        "aarch64", "arm64" -> "aarch64"
        else -> arch
    }
    return "$o-$a"
}

// cargo's cdylib basename differs by OS: tstjni.dll on Windows (no lib prefix),
// libtstjni.dylib on macOS, libtstjni.so on Linux.
fun cargoLibName(triple: String): String = when {
    triple.startsWith("windows") -> "tstjni.dll"
    triple.startsWith("macos") -> "libtstjni.dylib"
    else -> "libtstjni.so"
}

// JAR resource name: ALWAYS libtstjni.<ext> on every platform (NativeLoader
// expects the lib prefix everywhere; Windows tstjni.dll is renamed on copy).
fun resourceLibName(triple: String): String = when {
    triple.startsWith("windows") -> "libtstjni.dll"
    triple.startsWith("macos") -> "libtstjni.dylib"
    else -> "libtstjni.so"
}

// --- Dev mode: build current platform's cdylib (release) via cargo. This
//     links vendored libsrt + mbedTLS, so SRT_FORCE_VENDORED=1 is
//     required; the first cold build compiles libsrt (~3-5 min), warm is seconds.
val cargoBuild = tasks.register<Exec>("cargoBuild") {
    onlyIf { nativeStagingDir == null }
    workingDir = workspaceRoot
    environment("SRT_FORCE_VENDORED", "1")
    val cargoCmd = mutableListOf("cargo", "build", "--release", "-p", "tst-jni")
    if (jniTestHooks) {
        // Build the test-only panic probe symbol into the cdylib.
        cargoCmd.addAll(listOf("--features", "jni-test-hooks"))
    }
    commandLine(cargoCmd)
}

// --- Dev mode: stage the just-built cdylib into native/<currentTriple>/,
//     renaming to the JAR resource name (matters on Windows).
val copyNative = tasks.register<Copy>("copyNative") {
    onlyIf { nativeStagingDir == null }
    dependsOn(cargoBuild)
    val t = currentTriple()
    from(File(workspaceRoot, "target/release/${cargoLibName(t)}"))
    into(resourcesNativeRoot.dir(t))
    rename { resourceLibName(t) }
}

// --- Staging mode (CI assemble): mirror ALL pre-built native/<triple>/* libs
//     from the staging dir into resources. No cargo, no tests. Sync (not Copy)
//     so a native left behind by an earlier local build cannot ride along.
val stageNative = tasks.register<Sync>("stageNative") {
    onlyIf { nativeStagingDir != null }
    // config-time guard: prevents File(null, "native") NPE during configuration; onlyIf gates execution
    if (nativeStagingDir != null) {
        from(File(nativeStagingDir, "native"))
        into(resourcesNativeRoot)
    }
}

tasks.named("processResources") { dependsOn(copyNative, stageNative) }

// sourcesJar (generated by the vanniktech publish plugin) includes
// src/main/resources, where copyNative and stageNative put the native
// libraries: a sources artefact carries none of them, so it needs no build.
tasks.withType<Jar>().configureEach {
    if (name == "sourcesJar") {
        exclude("native/**")
    }
}

tasks.test {
    dependsOn(copyNative) // dev-mode native; assemble job runs `jar`, not `test`.
    useJUnitPlatform()
    testLogging {
        showStandardStreams = true
        exceptionFormat = org.gradle.api.tasks.testing.logging.TestExceptionFormat.FULL
    }
    // The scenario tests read the shared fixtures outside this project; as
    // inputs, a changed golden or corpus reruns them instead of leaving the
    // task up to date.
    inputs.dir("../../crates/tst-integration/tests/fixtures/scenarios")
        .withPropertyName("scenarioFixtures")
        .withPathSensitivity(PathSensitivity.RELATIVE)
    // RedactionTest reads the redaction vectors tst-core's tests share.
    inputs.file("../../crates/tst-core/tests/fixtures/redact/vectors.tsv")
        .withPropertyName("redactVectors")
        .withPathSensitivity(PathSensitivity.RELATIVE)
    // -Xcheck:jni: HotSpot's built-in JNI verifier. It catches the
    // JNI-semantic bug class — invalid/stale handles, local-ref leaks,
    // env misuse across threads — which memory sanitizers
    // cannot see. Violations abort the JVM ("FATAL ERROR in native
    // method"), so regressions fail this gating test job loudly. Cost at
    // our test scale is negligible.
    jvmArgs("-Xcheck:jni")
    // Gate PanicIsolationTest (@EnabledIfSystemProperty) on the probe being built.
    if (jniTestHooks) {
        systemProperty("tst.jniTestHooks", "true")
    }
    // Reflection-based ordinal-boundary tests (MuxerConfigOrdinalTest) call
    // Muxer.nOpen via setAccessible(true). No --add-opens is required: the
    // library JAR is on the classpath (unnamed module), so the module system
    // doesn't restrict deep reflection.
}

// --- Examples: runnable programs under src/examples/java, compiled against
//     the library (never packaged into the JAR). `test` depends on their
//     compilation so every CI leg proves they still build; docs/languages/jvm.md
//     carries their text and JvmGuideExamplesTest keeps it identical.
//     Run one with: ./gradlew runServeWhep --args='input.ts'
val examples = sourceSets.create("examples") {
    compileClasspath += sourceSets.main.get().output
    runtimeClasspath += sourceSets.main.get().output
}

tasks.register<JavaExec>("runServeWhep") {
    group = "examples"
    description = "Serve an MPEG-TS file over WebRTC (WHEP): --args='<input.ts> [whep-url]'"
    dependsOn(copyNative, tasks.named("processResources"))
    classpath = examples.runtimeClasspath
    mainClass.set("ServeWhep")
    // Relative input paths resolve against the directory gradlew ran from.
    workingDir = gradle.startParameter.currentDir
}

tasks.named("test") { dependsOn(tasks.named(examples.compileJavaTaskName)) }

// --- Module-path smoke: a named consumer module compiled and run against the
//     jar itself (never the exploded classes), so a package missing from
//     module-info fails here instead of in a user's build. The smoke sources
//     are not packaged. Uses the toolchain JDK, not the `java` on PATH.
val moduleSmokeSrc = layout.projectDirectory.dir("src/moduleSmoke/java")
val moduleSmokeOut = layout.buildDirectory.dir("moduleSmoke/classes")
val jarFile = tasks.named<Jar>("jar").flatMap { it.archiveFile }
val toolchains = extensions.getByType<JavaToolchainService>()

val compileModuleSmoke = tasks.register<JavaCompile>("compileModuleSmoke") {
    source(moduleSmokeSrc)
    destinationDirectory.set(moduleSmokeOut)
    classpath = files()
    javaCompiler.set(toolchains.compilerFor { languageVersion.set(JavaLanguageVersion.of(17)) })
    options.encoding = "UTF-8"
    options.compilerArgs.addAll(listOf("--module-path", jarFile.get().asFile.path))
    // The jar refuses a hooks build, so under the flag the smoke is skipped and the jar is not requested.
    if (!jniTestHooks) dependsOn(tasks.named("jar"))
    inputs.files(provider { jarFile.get().asFile })
    onlyIf("the jar refuses to package a jni-test-hooks library") { !jniTestHooks }
}

val modulePathSmoke = tasks.register<JavaExec>("modulePathSmoke") {
    group = "verification"
    description = "Run a named module against the assembled jar on the module path"
    dependsOn(compileModuleSmoke)
    onlyIf("the jar refuses to package a jni-test-hooks library") { !jniTestHooks }
    javaLauncher.set(toolchains.launcherFor { languageVersion.set(JavaLanguageVersion.of(17)) })
    classpath = files()
    jvmArgs(
        "--module-path",
        listOf(jarFile.get().asFile.path, moduleSmokeOut.get().asFile.path)
            .joinToString(File.pathSeparator),
    )
    mainModule.set("org.tstrans.smoke")
    mainClass.set("org.tstrans.smoke.Main")
}

tasks.named("check") { dependsOn(modulePathSmoke) }

// javac (like javadoc below) defaults to the platform charset, which is
// windows-1252 on the Windows CI runner and rejects the UTF-8 arrows / § /
// em-dashes that appear in source comments. Force UTF-8 so main + test
// compilation is deterministic across every platform.
tasks.withType<JavaCompile>().configureEach {
    options.encoding = "UTF-8"
}

// --- Completeness guard: in staging mode, fail `jar` if any gating native lib
//     is missing from the staging input (no silent truncation). Checked against
//     the input, not the resources dir, which may hold stale local copies.
//     Any mode refuses a probe-enabled native: the jni-test-hooks library
//     must never be packaged.
tasks.named<Jar>("jar") {
    doFirst {
        if (jniTestHooks) {
            throw GradleException(
                "refusing to package a jni-test-hooks native library; rebuild without -PjniTestHooks"
            )
        }
        if (nativeStagingDir != null) {
            val missing = gatingTriples.filter {
                !File(nativeStagingDir, "native/$it/${resourceLibName(it)}").exists()
            }
            if (missing.isNotEmpty()) {
                throw GradleException("fat JAR missing gating native libs for: $missing")
            }
            logger.lifecycle("fat JAR native libs: all gating triples present: $gatingTriples")
        }
    }
}

// ---------------------------------------------------------------------------
// Maven Central publishing (org.tstrans:tstrans-jvm). The published main
// artifact is the FAT jar, so publishing runs with -PnativeStagingDir set (the
// `jar` completeness guard above then also protects the publish). Version comes
// from -Pversion=<x.y.z> (CI passes the git tag without its leading `v`).
// ---------------------------------------------------------------------------
group = "org.tstrans"

// Publishing must carry an explicit version; never publish "unspecified".
if (project.version == "unspecified" &&
    gradle.startParameter.taskNames.any {
        it.contains("publishToMavenCentral") || it.contains("publishAllPublicationsTo")
    }) {
    throw GradleException("Set -Pversion=<x.y.z> when publishing (got 'unspecified').")
}

// module-info.java + native methods can make strict javadoc fail; Central only
// requires the javadoc jar to exist, not to be lint-clean. UTF-8 encoding is
// required because source comments contain § and em-dashes (valid UTF-8, but
// javadoc defaults to US-ASCII).
tasks.withType<Javadoc>().configureEach {
    with(options as StandardJavadocDocletOptions) {
        encoding = "UTF-8"       // read sources as UTF-8 (they contain § and em-dashes)
        charSet = "UTF-8"
        docEncoding = "UTF-8"
        addStringOption("Xdoclint:none", "-quiet")
    }
}

// org.tstrans.internal is not exported by module-info: leave its files out
// of the published docs, which would otherwise present it as API. The source
// path still resolves it for the shells that import it.
tasks.javadoc {
    exclude("org/tstrans/internal/**")
    (options as StandardJavadocDocletOptions).addStringOption(
        "-source-path",
        sourceSets.main.get().java.srcDirs.joinToString(File.pathSeparator),
    )
}

mavenPublishing {
    // Explicit (do not rely on auto-detection for the plain `java` plugin):
    // publish the java component + real sources and javadoc jars.
    // Real javadoc jar — the Javadoc task above is configured for UTF-8 so the
    // § / em-dash characters in source comments no longer break generation.
    configure(JavaLibrary(javadocJar = JavadocJar.Javadoc(), sourcesJar = SourcesJar.Sources()))

    // Central Portal, manual release: the upload is validated + staged; a human
    // clicks "Publish" in the Portal UI. (0.36: no SonatypeHost arg needed —
    // Central Portal is the default.)
    publishToMavenCentral(automaticRelease = false)
    signAllPublications()

    coordinates("org.tstrans", "tstrans-jvm", project.version.toString())

    pom {
        name.set("tstrans-jvm")
        description.set(
            "JVM (JDK 17+) bindings for MPEG-TS muxing/demuxing, MISB ST 0601 KLV, " +
                "codec parsing, and SRT/RTP (incl. RTSP) transport"
        )
        inceptionYear.set("2026")
        url.set("https://github.com/aklofas/ts-transformer")
        licenses {
            license {
                name.set("MIT License")
                url.set("https://opensource.org/licenses/MIT")
                distribution.set("repo")
            }
            license {
                name.set("The Apache License, Version 2.0")
                url.set("https://www.apache.org/licenses/LICENSE-2.0.txt")
                distribution.set("repo")
            }
        }
        developers {
            developer {
                id.set("aklofas")
                name.set("Andrew Klofas")
                email.set("aklofas@gmail.com")
                url.set("https://github.com/aklofas")
            }
        }
        scm {
            url.set("https://github.com/aklofas/ts-transformer")
            connection.set("scm:git:https://github.com/aklofas/ts-transformer.git")
            developerConnection.set("scm:git:ssh://git@github.com/aklofas/ts-transformer.git")
        }
    }
}
