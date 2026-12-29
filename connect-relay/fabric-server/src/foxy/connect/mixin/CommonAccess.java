package foxy.connect.mixin;

import net.minecraft.class_2535;
import net.minecraft.class_8609;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.gen.Accessor;

@Mixin(value=class_8609.class,remap=false)
public interface CommonAccess {
    @Accessor("field_45013") class_2535 foxy$connection();
}
