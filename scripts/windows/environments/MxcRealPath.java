import java.lang.classfile.*;
import java.lang.constant.*;
import java.lang.instrument.*;
import java.security.ProtectionDomain;

// Loaded only in a write shell that opted in to the Android Gradle environment.
// Gradle may launch another JDK. Keep the entry point compatible with Java 17
// and defer references to the Class-File API until the JVM supports it.
public final class MxcRealPath {
    public static void premain(String args, Instrumentation vm) throws Exception {
        if (Runtime.version().feature() < 24) return;
        WindowsResolver.install(vm);
    }
}

final class WindowsResolver implements ClassFileTransformer {
    private static final String TYPE = "sun.nio.fs.WindowsLinkSupport";
    private static final ClassDesc PATH = ClassDesc.of("sun.nio.fs.WindowsPath");
    private static final MethodTypeDesc REAL =
        MethodTypeDesc.of(ConstantDescs.CD_String, PATH, ConstantDescs.CD_boolean);
    private static final MethodTypeDesc FINAL = MethodTypeDesc.of(ConstantDescs.CD_String, PATH);

    static void install(Instrumentation vm) throws Exception {
        Class<?> target;
        try {
            target = Class.forName(TYPE, false, null);
        } catch (ClassNotFoundException unsupported) {
            return;
        }
        if (!vm.isRetransformClassesSupported() || !vm.isModifiableClass(target)) return;
        var transformer = new WindowsResolver();
        vm.addTransformer(transformer, true);
        try {
            vm.retransformClasses(target);
        } finally {
            vm.removeTransformer(transformer);
        }
    }

    // Preserve the JDK implementation, including NOFOLLOW_LINKS. Only a
    // denied ancestor lookup may require a second attempt. getFinalPath
    // opens the requested target under the same token and resolves its
    // handle, so missing or inaccessible files cannot turn into successes.
    @Override
    public byte[] transform(ClassLoader loader, String name, Class<?> type,
                            ProtectionDomain domain, byte[] bytes) {
        if (loader != null || type == null || !TYPE.equals(type.getName())) return null;
        var api = ClassFile.of();
        var model = api.parse(bytes);
        if (model.methods().stream().noneMatch(m -> m.flags().has(java.lang.reflect.AccessFlag.STATIC)
                && m.methodName().equalsString("getFinalPath") && m.methodTypeSymbol().equals(FINAL))) {
            return null;
        }
        return api.transformClass(model, ClassTransform.transformingMethodBodies(
            m -> m.flags().has(java.lang.reflect.AccessFlag.STATIC)
                && m.methodName().equalsString("getRealPath") && m.methodTypeSymbol().equals(REAL),
            new CodeTransform() {
                public void accept(CodeBuilder b, CodeElement e) { b.with(e); }
                public void atEnd(CodeBuilder b) {
                    var handler = b.newBoundLabel();
                    var denied = b.newLabel();
                    var resolved = b.newLabel();
                    b.exceptionCatch(b.startLabel(), handler, handler,
                                     ClassDesc.of("java.nio.file.AccessDeniedException"));
                    // Keep the original exception on the stack. NOFOLLOW_LINKS
                    // and filesystems without final path support must still fail.
                    b.iload(1).ifeq(denied)
                     .aload(0).invokestatic(ClassDesc.of(TYPE), "getFinalPath", FINAL)
                     .dup().ifnonnull(resolved).pop()
                     .labelBinding(denied).athrow()
                     .labelBinding(resolved).areturn();
                }
            }));
    }
}
