package dev.propel.renew;

import static java.lang.constant.ConstantDescs.CD_void;

import java.lang.classfile.ClassFile;
import java.lang.classfile.ClassModel;
import java.lang.classfile.MethodModel;
import java.lang.classfile.MethodTransform;
import java.lang.classfile.instruction.ReturnInstruction;
import java.lang.constant.ClassDesc;
import java.lang.constant.MethodTypeDesc;
import java.lang.instrument.ClassFileTransformer;
import java.lang.instrument.Instrumentation;
import java.security.ProtectionDomain;
import java.security.SecureRandom;
import java.util.Map;
import java.util.Random;
import java.util.TreeMap;

/**
 * Has {@link Random} and {@link SecureRandom} report to {@link Unseeded}. Only method bodies change,
 * so the classes can be rewritten although the JVM loaded them long before:
 *
 * <pre>
 *   Random()                    ... Unseeded.made(this); return
 *   SecureRandom(...)           the same, in each constructor: all of them seed themselves
 *   setSeed(...)  (both)        ... Unseeded.seeded(this); return
 * </pre>
 */
final class Rewriter implements ClassFileTransformer {
    private static final String RANDOM = "java/util/Random";
    private static final String SECURE_RANDOM = "java/security/SecureRandom";
    private static final ClassDesc UNSEEDED = ClassDesc.of("dev.propel.renew.Unseeded");
    private static final MethodTypeDesc HOOK = MethodTypeDesc.of(CD_void, ClassDesc.of("java.util.Random"));

    /** Rewritten returns by class. */
    private final Map<String, Integer> sites = new TreeMap<>();

    private Throwable failure;

    /** Rewrites both, and answers what was rewritten. */
    static Map<String, Integer> run(Instrumentation inst) throws Exception {
        Rewriter rewriter = new Rewriter();
        inst.addTransformer(rewriter, true);
        try {
            inst.retransformClasses(Random.class, SecureRandom.class);
        } finally {
            inst.removeTransformer(rewriter);
        }
        if (rewriter.failure != null) throw new IllegalStateException(rewriter.failure);
        return rewriter.sites;
    }

    @Override
    public byte[] transform(
            Module module, ClassLoader loader, String name, Class<?> type, ProtectionDomain domain, byte[] bytes) {
        if (!RANDOM.equals(name) && !SECURE_RANDOM.equals(name)) return null;
        try {
            return rewrite(name, bytes);
        } catch (Throwable e) {
            failure = e; // The JVM would swallow it.
            return null;
        }
    }

    private byte[] rewrite(String name, byte[] bytes) {
        ClassFile file = ClassFile.of();
        ClassModel model = file.parse(bytes);
        sites.remove(name); // A class that this run is the first to need comes twice.
        return file.transformClass(model, (builder, element) -> {
            String hook = element instanceof MethodModel method ? hookOf(name, method) : null;
            if (hook == null) {
                builder.with(element);
                return;
            }
            builder.transformMethod((MethodModel) element, MethodTransform.transformingCode((code, instruction) -> {
                if (instruction instanceof ReturnInstruction) {
                    code.aload(0).invokestatic(UNSEEDED, hook, HOOK);
                    sites.merge(name, 1, Integer::sum);
                }
                code.with(instruction);
            }));
        });
    }

    private static String hookOf(String name, MethodModel method) {
        return switch (method.methodName().stringValue()) {
            case "setSeed" -> "seeded";
            case "<init>" -> name.equals(SECURE_RANDOM) || method.methodType().equalsString("()V") ? "made" : null;
            default -> null;
        };
    }
}
