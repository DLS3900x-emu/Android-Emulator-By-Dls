#!/system/bin/sh
# Adds Google's ARM translator (libndk_translation) to Android so apps and
# games that ship only ARM64 code can run. Aetheron runs this inside Android
# as root after it has made /system writable (adb remount) and copied the
# system partition of a Google x86_64 emulator image to $IMG.
#
# Usage: sh aetheron_arm_translation.sh <erofs image> [root prefix, for tests]
IMG=$1
R=${2:-}
M=/data/local/tmp/aetheron_nb_mnt

fail() { echo "AETHERON_ERR: $*"; exit 1; }

if [ -z "$R" ]; then
    mkdir -p $M || fail "cannot create $M"
    umount $M 2>/dev/null
    mount -t erofs -o loop,ro "$IMG" $M || fail "cannot open the Google system image inside Android"
    trap 'umount $M 2>/dev/null; rm -f "$IMG"' EXIT
    S=$M/system
else
    S=$IMG/system
fi

[ -f $S/lib64/libndk_translation.so ] || fail "this Google image has no ARM translator (use a Google APIs or Google Play x86_64 image, Android 11 or newer)"

# The translator wraps Android's own libraries, so it must come from the same Android version.
want=$(sed -n 's/^ro.build.version.sdk=//p' $S/build.prop | tail -n 1)
have=${AETHERON_GUEST_SDK:-$(getprop ro.build.version.sdk)}
[ "$want" = "$have" ] || fail "the Google image is for Android API $want but this Android is API $have; use the Google image for the same Android version"

for p in lib64/libndk_translation.so lib64/libberberis_exec_region.so lib64/arm64 bin/arm64 \
         bin/ndk_translation_program_runner_binfmt_misc_arm64 etc/binfmt_misc etc/berberis \
         etc/ld.config.arm64.txt etc/init/berberis_arm_or_arm64.rc; do
    [ -e $S/$p ] || continue
    rm -rf $R/system/$p
    mkdir -p $(dirname $R/system/$p)
    cp -a $S/$p $R/system/$p || fail "copying $p failed (is /system writable?)"
done
for f in $S/lib64/libproxy_arm64_to_x86_64_*.so; do
    [ -e "$f" ] && { cp -a "$f" $R/system/lib64/ || fail "copying $(basename $f) failed"; }
done

# Switch the translator on. Later property files override earlier ones, so
# old values are removed everywhere and the new ones go into /system/build.prop.
for f in $R/system/build.prop $R/system/etc/prop.default $R/system_ext/etc/build.prop $R/vendor/build.prop \
         $R/vendor/default.prop $R/odm/etc/build.prop $R/vendor/odm/etc/build.prop $R/product/etc/build.prop; do
    [ -f $f ] || continue
    sed -i -E -e '/^ro\.dalvik\.vm\.native\.bridge=/d' -e '/^ro\.enable\.native\.bridge\.exec=/d' \
        -e '/^ro\.dalvik\.vm\.isa\.arm64=/d' \
        -e '/arm64-v8a/!s/^(ro\.([a-z_]+\.)?product\.cpu\.abilist(64)?=.+)$/\1,arm64-v8a/' $f ||
        echo "warning: could not edit $f"
done
cat >> $R/system/build.prop <<'EOF'
# Added by Aetheron: ARM64 translation (Google libndk_translation)
ro.dalvik.vm.native.bridge=libndk_translation.so
ro.enable.native.bridge.exec=1
ro.dalvik.vm.isa.arm64=x86_64
EOF
grep -q '^ro.system.product.cpu.abilist=' $R/system/build.prop ||
    echo "ro.system.product.cpu.abilist=x86_64,arm64-v8a" >> $R/system/build.prop

[ -z "$R" ] && restorecon -R /system/lib64 /system/bin/arm64 /system/etc 2>/dev/null
sync
echo AETHERON_NB_OK
