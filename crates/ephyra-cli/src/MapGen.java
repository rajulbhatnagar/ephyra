// MapGen: the probe -> line table of the classes ephyra's JaCoCo coverage covers, built once
// when the worker starts, with JaCoCo's own Analyzer, one probe at a time. Written out by
// `ephyra worker-shim java`; run by `WorkerSpec::java` as
// `java MapGen <handler> <includes> <excludes> <class directory or jar>...`, which checks
// the handler and answers one ephyra::worker request with the table. Compile with JaCoCo
// core and ASM on the classpath, the same JaCoCo version as the agent.
import java.io.*;
import java.lang.reflect.*;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.charset.StandardCharsets;
import java.nio.file.*;
import java.util.*;
import java.util.zip.ZipFile;
import org.jacoco.core.JaCoCo;
import org.jacoco.core.analysis.*;
import org.jacoco.core.data.*;
import org.jacoco.core.instr.Instrumenter;
import org.jacoco.core.runtime.WildcardMatcher;
import org.objectweb.asm.Opcodes;

public class MapGen {
    public static void main(String[] args) throws Exception {
        PrintStream out = new PrintStream(new FileOutputStream(FileDescriptor.out), false, "UTF-8");
        System.setOut(System.err);
        String line = new BufferedReader(new InputStreamReader(System.in, StandardCharsets.UTF_8)).readLine();
        for (int i = 3; i < args.length; i++)
            if (!Files.isDirectory(Paths.get(args[i])) && !Files.isRegularFile(Paths.get(args[i])))
                fail("the classpath entry " + args[i] + " is not a directory or a file");
        handler(args[0], Arrays.copyOfRange(args, 3, args.length));
        WildcardMatcher includes = new WildcardMatcher(args[1]), excludes = new WildcardMatcher(args[2]);
        StringBuilder classes = new StringBuilder(), skipped = new StringBuilder();
        for (int i = 3; i < args.length; i++) {
            Path root = Paths.get(args[i]);
            TreeMap<String, Object> found = new TreeMap<>(); // name -> its path or zip entry
            ZipFile zip = null;
            try { // a jar that cannot be opened is skipped, as the JVM skips it
                if (Files.isDirectory(root)) {
                    // Links are followed, as the JVM follows them; a subtree that cannot be
                    // listed (or a link cycle) is noted, and the rest is read.
                    Files.walkFileTree(root, EnumSet.of(FileVisitOption.FOLLOW_LINKS), Integer.MAX_VALUE, new SimpleFileVisitor<Path>() {
                        @Override
                        public FileVisitResult visitFile(Path p, java.nio.file.attribute.BasicFileAttributes a) {
                            String rel = root.relativize(p).toString().replace(File.separatorChar, '/');
                            if (covered(rel, includes, excludes)) found.put(rel, p);
                            return FileVisitResult.CONTINUE;
                        }

                        @Override
                        public FileVisitResult visitFileFailed(Path p, IOException e) {
                            skipped.append(skipped.length() > 0 ? "," : "").append('[').append(q(p.toString())).append(',').append(q(String.valueOf(e))).append(']');
                            return FileVisitResult.CONTINUE;
                        }
                    });
                } else {
                    zip = new ZipFile(root.toFile());
                    for (var e : Collections.list(zip.entries()))
                        if (!e.getName().startsWith("META-INF/") && covered(e.getName(), includes, excludes)) found.put(e.getName(), e);
                }
            } catch (IOException | UncheckedIOException e) {
                found.clear();
                skipped.append(skipped.length() > 0 ? "," : "").append('[').append(q(args[i])).append(',').append(q(String.valueOf(e))).append(']');
            }
            for (var c : found.entrySet()) {
                try { // what cannot be read or instrumented is skipped, as the agent skips it
                    Object at = c.getValue();
                    byte[] bytes = at instanceof Path ? Files.readAllBytes((Path) at) : zip.getInputStream((java.util.zip.ZipEntry) at).readAllBytes();
                    map(bytes, c.getKey(), classes);
                } catch (Exception | StackOverflowError | LinkageError e) {
                    skipped.append(skipped.length() > 0 ? "," : "").append('[').append(q(c.getKey())).append(',').append(q(String.valueOf(e))).append(']');
                }
            }
            if (zip != null) zip.close();
        }
        String id = line.substring(6, line.indexOf(','));
        out.print("{\"id\":" + id + ",\"output\":{\"jacoco\":" + q(JaCoCo.VERSION) + ",\"classes\":[" + classes + "],\"skipped\":[" + skipped + "]}}\n");
        out.flush();
    }

    // The handler EphyraWorker calls must be there, on the worker's classpath (not MapGen's
    // tools): public static String handle(String), which a class outside its package can
    // call, as EphyraWorker does. Its static initializer is not run here.
    static void handler(String name, String[] classpath) {
        Method m = null;
        try {
            URL[] urls = new URL[classpath.length];
            for (int i = 0; i < classpath.length; i++) urls[i] = Paths.get(classpath[i]).toUri().toURL();
            m = Class.forName(name, false, new URLClassLoader(urls, ClassLoader.getPlatformClassLoader())).getMethod("handle", String.class);
        } catch (ClassNotFoundException | NoSuchMethodException | LinkageError | java.net.MalformedURLException e) {
            fail("the handler " + name + ": " + e);
        }
        if (!Modifier.isStatic(m.getModifiers()) || m.getReturnType() != String.class)
            fail("the handler " + name + " must have public static String handle(String)");
        if (!m.canAccess(null)) // the class-file access of the class and of its declarer
            fail("the handler " + name + ": its handle, declared by " + m.getDeclaringClass().getName() + ", cannot be called from outside its package");
    }

    static void fail(String why) {
        System.err.println("MapGen: " + why);
        System.exit(2);
    }

    static boolean covered(String rel, WildcardMatcher includes, WildcardMatcher excludes) {
        if (!rel.endsWith(".class") || rel.endsWith("module-info.class") || rel.endsWith("package-info.class")) return false;
        String name = rel.substring(0, rel.length() - 6).replace('/', '.');
        return includes.matches(name) && !excludes.matches(name);
    }

    // One class: {"id", "name", "file", "probes", "methods": [[name, desc, [lines]]], "map": [[method, line, ...] per probe]}.
    // A synthetic class (the agent instruments it, the Analyzer does not report it) has no methods.
    static void map(byte[] bytes, String where, StringBuilder out) throws Exception {
        long[] id = {0};
        int[] probes = {0};
        String[] vmName = {null};
        new Instrumenter((classid, name, count, mv) -> { id[0] = classid; vmName[0] = name; probes[0] = Math.max(probes[0], count); mv.visitInsn(Opcodes.ACONST_NULL); return 1; }).instrument(bytes, where);
        if (probes[0] == 0) return; // no code: the agent records nothing for it
        IClassCoverage all = analyze(bytes, where, null);
        List<IMethodCoverage> methods = all == null ? List.of() : new ArrayList<>(all.getMethods());
        StringBuilder m = new StringBuilder(), p = new StringBuilder();
        for (IMethodCoverage method : methods) m.append(m.length() > 0 ? "," : "").append('[').append(q(method.getName())).append(',').append(q(method.getDesc())).append(",[").append(lines(method, false)).append("]]");
        for (int probe = 0; probe < probes[0]; probe++) {
            StringBuilder pairs = new StringBuilder();
            if (all != null) {
                boolean[] set = new boolean[probes[0]];
                set[probe] = true;
                List<IMethodCoverage> hit = new ArrayList<>(analyze(bytes, where, new ExecutionData(id[0], vmName[0], set)).getMethods());
                for (int k = 0; k < hit.size(); k++) for (String l : lines(hit.get(k), true).split(",")) if (!l.isEmpty()) pairs.append(pairs.length() > 0 ? "," : "").append(k).append(',').append(l);
            }
            p.append(probe > 0 ? "," : "").append('[').append(pairs).append(']');
        }
        String file = all == null || all.getSourceFileName() == null ? "null" : q((all.getPackageName().isEmpty() ? "" : all.getPackageName() + "/") + all.getSourceFileName());
        out.append(out.length() > 0 ? "," : "").append(String.format("{\"id\":\"%016x\",\"name\":%s,\"file\":%s,\"probes\":%d,\"methods\":[%s],\"map\":[%s]}", id[0], q(vmName[0]), file, probes[0], m, p));
    }

    static IClassCoverage analyze(byte[] bytes, String where, ExecutionData data) throws IOException {
        ExecutionDataStore store = new ExecutionDataStore();
        if (data != null) store.put(data);
        CoverageBuilder builder = new CoverageBuilder();
        new Analyzer(store, builder).analyzeClass(bytes, where);
        return builder.getClasses().isEmpty() ? null : builder.getClasses().iterator().next();
    }

    // The method's lines with code, or (covered) those a probe set reached.
    static String lines(IMethodCoverage method, boolean covered) {
        StringBuilder b = new StringBuilder();
        for (int l = method.getFirstLine(); l > 0 && l <= method.getLastLine(); l++) {
            int status = method.getLine(l).getStatus();
            if (covered ? status == ICounter.FULLY_COVERED || status == ICounter.PARTLY_COVERED : status != ICounter.EMPTY) b.append(b.length() > 0 ? "," : "").append(l);
        }
        return b.toString();
    }

    static String q(String s) {
        StringBuilder b = new StringBuilder("\"");
        for (char c : s.toCharArray()) {
            if (c == '"' || c == '\\') b.append('\\').append(c);
            else if (c < 0x20 || c == 0x2028 || c == 0x2029) b.append(String.format("\\u%04x", (int) c));
            else b.append(c);
        }
        return b.append('"').toString();
    }
}
