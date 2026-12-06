import java.nio.file.*;
import java.util.*;

class ClassSurfaceCache {
    /** Per-source declaration surface. */
    static final class FileRec {
        String hash = "";
        boolean compiled = false;
        final List<String> structs = new ArrayList<>();
        final List<String> funcs = new ArrayList<>();
        final List<String> flats = new ArrayList<>();
    }

    /** SHA-1 hex of a file's bytes (content identity, never mtime). */
    static String sha1(Path f) {
        try {
            var md = java.security.MessageDigest.getInstance("SHA-1");
            byte[] h = md.digest(Files.readAllBytes(f));
            StringBuilder sb = new StringBuilder(h.length * 2);
            for (byte b : h) sb.append(String.format("%02x", b & 0xff));
            return sb.toString();
        } catch (Exception e) {
            return "";
        }
    }
}
