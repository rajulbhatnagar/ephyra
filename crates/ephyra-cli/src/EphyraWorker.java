// EphyraWorker: answers ephyra::worker requests for a JVM under the JaCoCo agent, with each
// request's probes in the reply. Written out by `ephyra worker-shim java`; started by
// `WorkerSpec::java`. `java EphyraWorker <handler class>` calls the handler's
// `public static String handle(String input)` with the input as JSON text; it returns the
// output as JSON text. A throwable becomes {"exception": "<class>", "message": "<text>"}.
// Needs no JaCoCo jar to compile; what the handler prints goes to stderr.
import java.io.*;
import java.lang.reflect.*;
import java.nio.charset.StandardCharsets;
import java.util.Base64;

public class EphyraWorker {
    public static void main(String[] args) throws Throwable {
        PrintStream out = new PrintStream(new FileOutputStream(FileDescriptor.out), false, "UTF-8");
        System.setOut(System.err); // the protocol keeps fd 1
        Class<?> api = Class.forName("org.jacoco.agent.rt.IAgent");
        Object agent = Class.forName("org.jacoco.agent.rt.RT").getMethod("getAgent").invoke(null);
        Method dump = api.getMethod("getExecutionData", boolean.class);
        String version = q((String) api.getMethod("getVersion").invoke(agent));
        // Loaded, not initialized: its static initializer runs in the first request. MapGen
        // checked its signature; a failing initializer is every request's exception.
        Method handle = Class.forName(args[0], false, EphyraWorker.class.getClassLoader()).getMethod("handle", String.class);
        BufferedReader in = new BufferedReader(new InputStreamReader(System.in, StandardCharsets.UTF_8));
        dump.invoke(agent, true); // what ran before the first request is no request's
        Throwable broken = null; // the handler's failed initialization
        boolean initialized = false;
        for (String line; (line = in.readLine()) != null; ) {
            // ephyra writes {"id":N,"seed":S,"deadline_ms":D,"input":...}, in that order.
            String id = line.substring(6, line.indexOf(',')), output, trace = "";
            String input = line.substring(line.indexOf(",\"input\":") + 9, line.length() - 1);
            if (!initialized) { // in the first request, the class invoke would initialize
                initialized = true;
                Class<?> c = handle.getDeclaringClass();
                try {
                    Class.forName(c.getName(), true, c.getClassLoader());
                } catch (Throwable e) { // the class stays unusable: every request's exception
                    broken = e;
                }
            }
            // Only handle's own throwables are a request's; anything else ends the worker. A
            // class handle uses that fails is per request (InvocationTargetException).
            Throwable t = broken;
            Object result = null;
            if (t == null) {
                try {
                    result = handle.invoke(null, input);
                } catch (InvocationTargetException e) {
                    t = e.getCause();
                }
            }
            output = t == null ? String.valueOf(result).replace('\n', ' ').replace('\r', ' ') : null;
            if (t != null) {
                for (int i = 0; i < 16 && t.getCause() != null; i++) t = t.getCause(); // the root cause
                String m = String.valueOf(t.getMessage());
                output = "{\"exception\":" + q(t.getClass().getName()) + ",\"message\":" + q(m.substring(0, Math.min(m.length(), 4096))) + "}";
                StringBuilder frames = new StringBuilder();
                StackTraceElement[] st = t.getStackTrace();
                for (int i = 0; i < st.length && i < 64; i++)
                    frames.append(i > 0 ? "," : "").append('[').append(q(st[i].getClassName())).append(',').append(st[i].getLineNumber()).append(']');
                trace = ",\"trace\":[" + frames + "]";
            }
            String exec = Base64.getEncoder().encodeToString((byte[]) dump.invoke(agent, true));
            out.print("{\"id\":" + id + ",\"output\":" + output + ",\"ephyra\":{\"v\":" + version + ",\"jacoco\":\"" + exec + "\"" + trace + "}}\n");
            out.flush();
        }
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
