package foxy.connect;

import java.nio.file.Files;
import java.nio.file.Path;
import java.io.IOException;
import java.security.GeneralSecurityException;
import java.security.KeyFactory;
import java.security.PublicKey;
import java.security.Signature;
import java.nio.charset.StandardCharsets;
import java.security.spec.X509EncodedKeySpec;
import java.util.IdentityHashMap;
import java.util.UUID;
import net.fabricmc.loader.api.FabricLoader;
import net.minecraft.class_2535;
import net.minecraft.class_2561;

// Only an in-process trusted transport can supply the actual ClientConnection.
// No player packet, username, loopback address or command registers a connection.
public final class ServerAdapter {
    private static final IdentityHashMap<class_2535,Lease> links = new IdentityHashMap<>();
    private static final PublicKey KEY = loadPin();

    private static PublicKey loadPin() {
        Path file = FabricLoader.getInstance().getConfigDir().resolve("foxy-connect-admission.der");
        try {
            if (!Files.isRegularFile(file) || Files.size(file) != 44) return null;
            return KeyFactory.getInstance("Ed25519").generatePublic(new X509EncodedKeySpec(Files.readAllBytes(file)));
        } catch (IOException | GeneralSecurityException e) {
            return null;
        }
    }

    static boolean verifyOpen(String body, byte[] signature) {
        if (KEY == null) return false;
        try {
            Signature verifier = Signature.getInstance("Ed25519");
            verifier.initVerify(KEY);
            verifier.update(body.getBytes(StandardCharsets.US_ASCII));
            return verifier.verify(signature);
        } catch (GeneralSecurityException e) {
            return false;
        }
    }

    public static synchronized UUID begin(class_2535 connection, UUID room, UUID invitation, String role) {
        if (KEY == null || connection == null || links.size() >= 2 || links.containsKey(connection) ||
            room == null || invitation == null || !("host".equals(role) || "guest".equals(role))) return null;
        for (Lease current : links.values()) {
            if (!current.room.equals(room) || !current.invitation.equals(invitation)
                || current.role.equals(role)) return null;
        }
        Lease lease = new Lease(KEY,room,invitation,role);
        links.put(connection,lease);
        return lease.challenge();
    }

    public static synchronized boolean renew(class_2535 connection,String body,String signature) {
        Lease lease = links.get(connection);
        return lease != null && lease.accept(body,signature);
    }

    public static synchronized boolean admitted(class_2535 connection) {
        Lease lease = links.get(connection);
        return lease != null && lease.live();
    }

    public static synchronized boolean matches(class_2535 connection,UUID actual) {
        Lease lease = links.get(connection);
        return lease != null && lease.matches(actual);
    }

    public static synchronized void forget(class_2535 connection) {
        Lease lease = links.remove(connection);
        if (lease != null) lease.close();
    }

    public static void revoke(class_2535 connection) {
        forget(connection);
        connection.method_10747(class_2561.method_43470("Foxy Connect: session ended"));
    }

    public static void tick(class_2535 connection) {
        boolean expired;
        synchronized (ServerAdapter.class) {
            Lease lease = links.get(connection);
            expired = lease != null && lease.expired();
        }
        if (expired) revoke(connection);
    }

    private ServerAdapter() {}
}
