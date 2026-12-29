package foxy.connect.mixin;

import com.mojang.authlib.GameProfile;
import foxy.connect.ServerAdapter;
import net.minecraft.class_2535;
import net.minecraft.class_2561;
import net.minecraft.class_2915;
import net.minecraft.class_3248;
import net.minecraft.server.MinecraftServer;
import org.spongepowered.asm.mixin.Final;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.Shadow;
import org.spongepowered.asm.mixin.Unique;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfo;

@Mixin(value=class_3248.class,remap=false)
abstract class LoginGuard {
    @Shadow @Final private class_2535 field_14158;
    @Shadow @Final private MinecraftServer field_14162;
    @Unique private boolean foxy$denied;

    @Inject(method="method_12641",at=@At("HEAD"),cancellable=true)
    private void foxy$hello(class_2915 packet,CallbackInfo ci) {
        if (foxy$denied || !field_14162.method_3828() || !ServerAdapter.admitted(field_14158)) {
            ci.cancel();
            if (foxy$denied) return;
            foxy$denied = true;
            // A synchronous vanilla disconnect must not wait on its own Netty event loop.
            class_3248 handler = (class_3248)(Object)this;
            field_14162.execute(() -> handler.method_14380(class_2561.method_43470("Foxy Connect: verified session required")));
        }
    }

    @Inject(method="method_52420",at=@At("HEAD"),cancellable=true)
    private void foxy$success(GameProfile profile,CallbackInfo ci) {
        if (!field_14162.method_3828() || !ServerAdapter.matches(field_14158,profile.getId())) {
            ci.cancel();
            ((class_3248)(Object)this).method_14380(class_2561.method_43470("Foxy Connect: profile mismatch"));
        }
    }
}
