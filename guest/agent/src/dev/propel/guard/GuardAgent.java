package dev.propel.guard;

import java.lang.classfile.*;
import java.lang.classfile.instruction.InvokeInstruction;
import java.lang.classfile.instruction.ReturnInstruction;
import java.lang.constant.ClassDesc;
import java.lang.constant.MethodTypeDesc;
import java.lang.instrument.ClassFileTransformer;
import java.lang.instrument.Instrumentation;
import java.security.ProtectionDomain;
import java.util.*;
import java.util.concurrent.ConcurrentHashMap;
import java.util.jar.JarFile;

import static java.lang.constant.ConstantDescs.CD_long;

/**
 * propel-guard-agent: stock-JDK (25+) -javaagent that moves java.util.Timer onto a monotonic
 * scheduling clock, so a forward CLOCK_REALTIME step cannot trigger a fixed-rate catch-up storm.
 * Uses only the JDK's own java.lang.classfile API (JEP 484) - no ASM, no dependencies.
 *
 * Rewrites (method bodies only, so it is retransformation-safe):
 *   Timer, TimerThread : System.currentTimeMillis()      -> PropelClock.millis()
 *   Timer              : Date.getTime()                  -> PropelClock.fromDate(Date)
 *   TimerTask          : scheduledExecutionTime() result -> PropelClock.toWall(long)
 */
public final class GuardAgent {
    private static final Set<String> TARGETS = Set.of("java/util/Timer", "java/util/TimerThread", "java/util/TimerTask");
    private static final ClassDesc CLOCK = ClassDesc.of("dev.propel.guard.PropelClock");
    private static final ClassDesc SYSTEM = ClassDesc.of("java.lang.System");
    private static final ClassDesc DATE = ClassDesc.of("java.util.Date");
    private static final MethodTypeDesc V_J = MethodTypeDesc.of(CD_long);
    private static final MethodTypeDesc DATE_J = MethodTypeDesc.of(CD_long, DATE);
    private static final MethodTypeDesc J_J = MethodTypeDesc.of(CD_long, CD_long);
    private static final Map<String, Integer> SITES = new ConcurrentHashMap<>();

    public static void premain(String args, Instrumentation inst) throws Exception { install(inst); }
    public static void agentmain(String args, Instrumentation inst) throws Exception { install(inst); }

    private static void install(Instrumentation inst) throws Exception {
        // 1. PropelClock must be visible to java.base classes -> bootstrap loader, and java.base must read it.
        //    Only PropelClock goes there (appending the whole agent jar would split the agent's own classes).
        java.nio.file.Path boot = java.nio.file.Files.createTempFile("propel-guard-boot", ".jar");
        try (var jo = new java.util.jar.JarOutputStream(java.nio.file.Files.newOutputStream(boot));
             var in = GuardAgent.class.getResourceAsStream("/dev/propel/guard/PropelClock.class")) {
            jo.putNextEntry(new java.util.jar.JarEntry("dev/propel/guard/PropelClock.class")); in.transferTo(jo); jo.closeEntry();
        }
        inst.appendToBootstrapClassLoaderSearch(new JarFile(boot.toFile()));
        Class<?> clock = Class.forName("dev.propel.guard.PropelClock", true, null);
        if (clock.getClassLoader() != null) throw new IllegalStateException("PropelClock not on the bootstrap loader");
        inst.redefineModule(Object.class.getModule(), Set.of(clock.getModule()), Map.of(), Map.of(), Set.of(), Map.of());

        // 2. Rewrite Timer / TimerThread / TimerTask (retransform: they may already be loaded).
        ClassFileTransformer t = new ClassFileTransformer() {
            @Override public byte[] transform(Module m, ClassLoader l, String name, Class<?> c, ProtectionDomain pd, byte[] buf) {
                if (name == null || !TARGETS.contains(name)) return null;
                try { return rewrite(name, buf); }
                catch (Throwable e) { System.err.println("[propel-guard] FAILED to rewrite " + name + ": " + e); e.printStackTrace(); return null; }
            }
        };
        inst.addTransformer(t, true);
        List<Class<?>> classes = new ArrayList<>();
        for (String n : TARGETS) classes.add(Class.forName(n.replace('/', '.'), false, null));
        inst.retransformClasses(classes.toArray(Class[]::new));
        inst.removeTransformer(t);   // targets are bootstrap classes, loaded exactly once

        int total = SITES.values().stream().mapToInt(Integer::intValue).sum();
        String summary = "sites=" + total + " " + new TreeMap<>(SITES);
        System.setProperty("propel.guard", summary);
        System.out.println("[propel-guard] java.util.Timer scheduling clock -> monotonic; rewrote " + summary);
        if (SITES.getOrDefault("java/util/TimerThread", 0) < 1) throw new IllegalStateException("TimerThread.mainLoop not rewritten: " + summary);
    }

    static byte[] rewrite(String className, byte[] buf) {
        ClassFile cf = ClassFile.of();
        ClassModel cm = cf.parse(buf);
        int[] n = {0};
        byte[] out = cf.transformClass(cm, (clb, ce) -> {
            if (!(ce instanceof MethodModel mm)) { clb.with(ce); return; }
            String method = mm.methodName().stringValue();
            clb.transformMethod(mm, MethodTransform.transformingCode((cb, e) -> {
                if (e instanceof InvokeInstruction i && i.opcode() == Opcode.INVOKESTATIC
                        && i.owner().asSymbol().equals(SYSTEM) && i.name().equalsString("currentTimeMillis")) {
                    cb.invokestatic(CLOCK, "millis", V_J); n[0]++;
                } else if (className.equals("java/util/Timer") && e instanceof InvokeInstruction i
                        && i.opcode() == Opcode.INVOKEVIRTUAL && i.owner().asSymbol().equals(DATE) && i.name().equalsString("getTime")) {
                    cb.invokestatic(CLOCK, "fromDate", DATE_J); n[0]++;
                } else if (className.equals("java/util/TimerTask") && method.equals("scheduledExecutionTime")
                        && e instanceof ReturnInstruction r && r.opcode() == Opcode.LRETURN) {
                    cb.invokestatic(CLOCK, "toWall", J_J); cb.with(e); n[0]++;
                } else {
                    cb.with(e);
                }
            }));
        });
        SITES.put(className, n[0]);
        return out;
    }
}
