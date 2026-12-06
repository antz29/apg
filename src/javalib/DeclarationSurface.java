import com.sun.source.tree.*;
import com.sun.source.util.*;
import javax.tools.*;
import java.nio.file.*;
import java.util.*;

class DeclarationSurface {
    /**
     * The declaration surface of a source javac dropped from bytecode
     * generation, recovered from a parse-only pass (a parse needs no
     * attribution, so an un-attributable file still parses). Erased parameter
     * types are unavailable without attribution, so the recovered function keys
     * carry no parameters; the struct FQNs are exact.
     */
    static ClassSurfaceCache.FileRec surfaceFromSource(Path file) {
        try {
            var compiler = ToolProvider.getSystemJavaCompiler();
            var fm = compiler.getStandardFileManager(null, null, null);
            var task = JavacSupport.newTask(compiler, fm, List.of(file));
            for (CompilationUnitTree u : task.parse()) {
                var sc = new SurfaceScanner();
                sc.useTask(task);
                sc.scan(u, null);
                ClassSurfaceCache.FileRec rec = new ClassSurfaceCache.FileRec();
                rec.compiled = true;
                rec.hash = ClassSurfaceCache.sha1(file.toAbsolutePath().normalize());
                rec.structs.addAll(sc.structs);
                rec.funcs.addAll(sc.funcs);
                rec.flats.addAll(sc.flats);
                return rec;
            }
        } catch (Throwable t) {
            /* fall through: no surface recoverable */
        }
        return null;
    }

    /**
     * Collects the declaration surface of one source file: the struct FQNs it
     * declares (in the same `pkg.Outer.Inner` form the Collector uses) and the
     * erased function keys `parent.name(params)`. Derived from the SAME tree
     * walk as the full scan, so the keys — and the implicit-constructor /
     * synthetic-member behaviour — match exactly.
     */
    static class SurfaceScanner extends TreePathScanner<Void, Void> {
        String pkg = "", cls = "";
        final List<String> structs = new ArrayList<>();
        final List<String> funcs = new ArrayList<>();
        final List<String> flats = new ArrayList<>();
        Trees trees;

        /** Attach the public-API attribution services for this task. */
        void useTask(JavacTask task) {
            this.trees = Trees.instance(task);
        }

        @Override
        public Void visitCompilationUnit(CompilationUnitTree cu, Void nil) {
            pkg = cu.getPackageName() == null ? "" : cu.getPackageName().toString();
            return super.visitCompilationUnit(cu, nil);
        }

        @Override
        public Void visitClass(ClassTree ct, Void nil) {
            String name = ct.getSimpleName().toString();
            if (name.isEmpty() || name.equals("<error>")) return super.visitClass(ct, nil);
            String outer = cls;
            cls = cls.isEmpty() ? name : cls + "." + name;
            String fqn = pkg.isEmpty() ? cls : pkg + "." + cls;
            structs.add(fqn);
            flats.add((pkg.isEmpty() ? "" : pkg + ".") + cls.replace('.', '$'));
            Void r = super.visitClass(ct, nil);
            cls = outer;
            return r;
        }

        @Override
        public Void visitMethod(MethodTree mt, Void nil) {
            if (insideAnonymousClass()) return super.visitMethod(mt, nil);
            String name = mt.getName().toString();
            if (name.equals("<error>")) return super.visitMethod(mt, nil);
            List<String> params = SymbolNaming.paramStrings(SymbolNaming.symOfDecl(trees, getCurrentPath(), mt));
            String parentFqn = pkg.isEmpty() ? cls : pkg + "." + cls;
            funcs.add(parentFqn + "." + name + "(" + String.join(",", params) + ")");
            return super.visitMethod(mt, nil);
        }

        boolean insideAnonymousClass() {
            for (TreePath p = getCurrentPath().getParentPath(); p != null; p = p.getParentPath()) {
                if (p.getLeaf() instanceof ClassTree ct) {
                    return ct.getSimpleName().length() == 0;
                }
            }
            return false;
        }
    }
}
