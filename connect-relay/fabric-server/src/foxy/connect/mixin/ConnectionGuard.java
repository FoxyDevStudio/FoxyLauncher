package foxy.connect.mixin;

import foxy.connect.ServerAdapter;
import foxy.connect.RelayChannel;
import java.net.InetSocketAddress;
import io.netty.channel.ChannelHandlerContext;
import net.minecraft.class_2535;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfo;

@Mixin(value=class_2535.class,remap=false)
abstract class ConnectionGuard {
    @Inject(method="channelActive",at=@At("HEAD"))
    private void foxy$transport(ChannelHandlerContext context, CallbackInfo ci) {
        if (context.channel().remoteAddress() instanceof InetSocketAddress peer
                && peer.getAddress().isLoopbackAddress()) {
            context.pipeline().addFirst("foxy-relay", new RelayChannel((class_2535)(Object)this));
        }
    }

    @Inject(method="method_10754",at=@At("HEAD"))
    private void foxy$tick(CallbackInfo ci) {
        ServerAdapter.tick((class_2535)(Object)this);
    }

    @Inject(method="channelInactive",at=@At("HEAD"))
    private void foxy$closed(ChannelHandlerContext context,CallbackInfo ci) {
        ServerAdapter.forget((class_2535)(Object)this);
    }
}
