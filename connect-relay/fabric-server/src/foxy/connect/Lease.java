package foxy.connect;

import java.nio.charset.StandardCharsets;
import java.security.GeneralSecurityException;
import java.security.PublicKey;
import java.security.Signature;
import java.util.Base64;
import java.util.UUID;

// One instance per transport endpoint. A grant never crosses connections.
public final class Lease {
    private final UUID challenge = UUID.randomUUID();
    private final PublicKey key;
    final UUID room;
    final UUID invitation;
    final String role;
    private String identity;
    private UUID minecraft;
    private long until;
    private long deadline = System.nanoTime() + 5_000_000_000L;
    private boolean closed;

    public Lease(PublicKey key, UUID room, UUID invitation, String role) {
        this.key = key;
        this.room = room;
        this.invitation = invitation;
        this.role = role;
    }
    public UUID challenge() { return challenge; }

    public synchronized boolean accept(String body, String encoded) {
        if (closed || key == null || body == null || body.length() > 384 ||
            encoded == null || encoded.length() != 88 || expired()) return false;
        try {
            Signature sig = Signature.getInstance("Ed25519");
            sig.initVerify(key);
            sig.update(body.getBytes(StandardCharsets.UTF_8));
            if (!sig.verify(Base64.getDecoder().decode(encoded))) return false;
            String[] f = body.split("\n",-1);
            if (f.length != 10 || !f[0].equals("foxy-connect/1.21.1") ||
                !(f[1].equals("host") || f[1].equals("guest")) || !f[1].equals(role) ||
                !f[2].equals(String.valueOf(room)) || !f[3].equals(String.valueOf(invitation)) ||
                !f[8].equals(challenge.toString())) return false;
            for (int i=2; i<=8; ++i) {
                UUID id = UUID.fromString(f[i]);
                if (!id.toString().equals(f[i]) || id.equals(new UUID(0,0))) return false;
            }
            String binding = body.substring(0,body.lastIndexOf('\n'));
            if (identity != null && !identity.equals(binding)) return false;
            long expiry = Long.parseLong(f[9]);
            long now = System.currentTimeMillis();
            if (expiry <= now || expiry <= until || expiry > now + 10_000) return false;
            identity = binding;
            minecraft = UUID.fromString(f[7]);
            until = expiry;
            deadline = System.nanoTime() + (expiry - now) * 1_000_000L;
            return true;
        } catch (GeneralSecurityException | IllegalArgumentException e) {
            return false;
        }
    }

    public synchronized boolean expired() {
        return closed || (identity != null && System.currentTimeMillis() >= until) ||
            System.nanoTime() - deadline >= 0;
    }

    public synchronized boolean live() {
        return identity != null && !expired();
    }

    public synchronized boolean matches(UUID actual) {
        return live() && minecraft.equals(actual);
    }

    public synchronized void close() { closed = true; }
}
