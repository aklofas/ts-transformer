pluginManagement {
    repositories {
        // Plugin Portal first (canonical plugin source), Maven Central as a
        // fallback: a transient Portal outage once killed a CI leg at plugin
        // RESOLUTION ("Plugin ... was not found ... Searched
        // in: Gradle Central Plugin Repository") while the same commit
        // resolved fine on the other legs. The vanniktech plugin marker +
        // implementation are mirrored on Central (verified end-to-end:
        // Central-only resolution succeeds in a fresh GRADLE_USER_HOME),
        // so either repository alone can satisfy the build's plugins. The
        // Portal serves none of this build's plugin files itself: it answers
        // every one with a redirect to Maven Central, so a runner that Maven
        // Central refuses gets no plugin through the Portal either.
        //
        // Google's mirror of Maven Central holds every file of this build,
        // the plugins included. It is last: Maven Central has answered "not
        // found" for a file it holds, and on a "not found" Gradle tries the
        // next repository. A 429, a 5xx, a reset or a read timeout instead
        // fails the build without asking the next one (and for a POM or
        // module file disables that repository for the rest of the build;
        // a jar is fetched only from the repository that gave its POM).
        // TSTRANS_MAVEN_MIRROR_FIRST=1 puts the mirror first, before the
        // Portal (build.gradle.kts reads it too); the CI resolve step,
        // scripts/ci/gradle-resolve.sh, sets it for the attempt after a
        // failed one, and for the rest of the job when that attempt
        // succeeds. Every file is pinned by SHA-256 in
        // gradle/verification-metadata.xml, so the mirror is trusted for
        // availability only.
        val mirrorFirst = System.getenv("TSTRANS_MAVEN_MIRROR_FIRST") == "1"
        fun mirror() = maven {
            name = "GoogleMavenCentralMirror"
            url = uri("https://maven-central.storage-download.googleapis.com/maven2/")
        }
        if (mirrorFirst) mirror()
        gradlePluginPortal()
        mavenCentral()
        if (!mirrorFirst) mirror()
    }
}

rootProject.name = "tstrans-jvm"
