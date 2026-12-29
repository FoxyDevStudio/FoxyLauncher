package foxy.connect;

import io.netty.buffer.ByteBuf;
import io.netty.channel.ChannelHandlerContext;
import io.netty.handler.codec.ByteToMessageDecoder;
import java.nio.charset.StandardCharsets;
import java.util.Base64;
import java.util.List;
import java.util.UUID;
import java.util.concurrent.TimeUnit;
import net.minecraft.class_2535;

// Only the relay wraps ingress. After the first lease ACK, egress is raw Minecraft.
public final class RelayChannel extends ByteToMessageDecoder {
    private enum State { PREFIX, OPEN, LEASE, PLAY, CLOSED }
    private State state = State.PREFIX;
    private final class_2535 connection;
    private UUID nonce;

    public RelayChannel(class_2535 connection) {
        this.connection = connection;
    }

    private void deny(ChannelHandlerContext ctx, ByteBuf in) {
        state = State.CLOSED;
        in.skipBytes(in.readableBytes());
        ServerAdapter.forget(connection);
        ctx.close();
    }

    @Override protected void decode(ChannelHandlerContext ctx, ByteBuf in, List<Object> out) {
        if (state == State.CLOSED) {
            in.skipBytes(in.readableBytes());
            return;
        }
        if (state == State.PREFIX) {
            if (in.getUnsignedByte(in.readerIndex()) != 0) {
                // Ordinary handshakes continue to LoginGuard without a lease.
                ctx.pipeline().remove(this);
                return;
            }
            in.skipBytes(1);
            state = State.OPEN;
            nonce = UUID.randomUUID();
            ctx.executor().schedule(() -> {
                if (state != State.PLAY && state != State.CLOSED) ctx.close();
            }, 5, TimeUnit.SECONDS);
            sendId(ctx, nonce);
            return;
        }
        if (state == State.OPEN) {
            if (in.readableBytes() < 33 + 64) return;
            UUID room = new UUID(in.readLong(), in.readLong());
            UUID invitation = new UUID(in.readLong(), in.readLong());
            int slot = in.readUnsignedByte();
            byte[] proof = new byte[64];
            in.readBytes(proof);
            String role = slot == 0 ? "host" : "guest";
            String open = String.join("\n", "foxy-open/1", nonce.toString(),
                    room.toString(), invitation.toString(), role);
            if (slot > 1 || !ServerAdapter.verifyOpen(open, proof)) {
                deny(ctx, in);
                return;
            }
            UUID challenge = ServerAdapter.begin(connection, room, invitation, role);
            if (challenge == null) {
                deny(ctx, in);
                return;
            }
            state = State.LEASE;
            sendId(ctx, challenge);
            return;
        }
        if (in.readableBytes() < 2) return;
        int start = in.readerIndex();
        int size = in.getUnsignedShort(start);
        if (size != 0) {
            if (state != State.PLAY || !ServerAdapter.admitted(connection)) {
                deny(ctx, in);
                return;
            }
            if (in.readableBytes() < 2 + size) return;
            in.skipBytes(2);
            out.add(in.readRetainedSlice(size));
            return;
        }
        if (in.readableBytes() < 4) return;
        int length = in.getUnsignedShort(start + 2);
        if (length == 0 || length > 384) {
            deny(ctx, in);
            return;
        }
        if (in.readableBytes() < 4 + length + 64) return;
        in.skipBytes(4);
        String body = in.readCharSequence(length, StandardCharsets.US_ASCII).toString();
        byte[] signature = new byte[64];
        in.readBytes(signature);
        if (!ServerAdapter.renew(connection, body, Base64.getEncoder().encodeToString(signature))) {
            deny(ctx, in);
            return;
        }
        if (state == State.LEASE) {
            state = State.PLAY;
            ctx.writeAndFlush(ctx.alloc().buffer(1).writeByte(1));
        }
    }

    private static void sendId(ChannelHandlerContext ctx, UUID id) {
        ctx.writeAndFlush(ctx.alloc().buffer(16).writeLong(id.getMostSignificantBits())
                .writeLong(id.getLeastSignificantBits()));
    }
}
