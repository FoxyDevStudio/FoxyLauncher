package foxy.connect.mixin;

import com.mojang.authlib.GameProfile;
import foxy.connect.ServerAdapter;
import net.minecraft.class_2535;
import net.minecraft.class_8610;
import net.minecraft.class_8736;
import org.spongepowered.asm.mixin.Final;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.Shadow;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfo;

@Mixin(value=class_8610.class,remap=false)
abstract class ConfigurationGuard {
    @Shadow @Final private GameProfile field_45022;

    @Inject(method="method_52408",at=@At("HEAD"),cancellable=true)
    private void foxy$ready(class_8736 packet,CallbackInfo ci) {
        class_2535 connection = ((CommonAccess)(Object)this).foxy$connection();
        if (!ServerAdapter.matches(connection,field_45022.getId())) {
            ci.cancel();
            ServerAdapter.revoke(connection);
        }
    }
}
