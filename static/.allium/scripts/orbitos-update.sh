#!/bin/sh
# BusyBox sh. The boot stub and this recovery script are installed with the base image.
set -eu
export LC_ALL=C
ROOT=${ROOT:-/mnt/SDCARD}
ROOT=${ROOT%/}
[ -n "$ROOT" ] || exit 1
base=$ROOT/.orbitos-update
tab=$(printf '\t')

die() { echo "$*" >&2; exit 1; }

identifier() {
    case "$1" in ''|[!a-zA-Z0-9]*|*[!a-zA-Z0-9_-]*) return 1 ;; esac
}

# Use a positive list even for authenticated packages. FAT ignores case, trailing
# dots and spaces, and exposes short aliases. Never pass archive paths to unzip -d.
safe() {
    case "$1" in
        ''|/*|*..*|*/|*//*|./*|*/./*|*/.|*.|*" "|*". /"*|*" /"*|*"."/*|*[!a-zA-Z0-9._/+\ \(\)-]*) return 1 ;;
    esac
    parent=$ROOT/$1
    while [ "$parent" != "$ROOT" ]; do
        [ ! -L "$parent" ] || return 1
        parent=${parent%/*}
    done
}

allowed() {
    safe "$3" || return 1
    lower=$(printf '%s' "$3" | tr 'A-Z' 'a-z')
    case "$lower" in
        .allium/scripts/orbitos-update.sh|.allium/scripts/orbitos-update.sh/*|.allium/*.db|.allium/state/*) return 1 ;;
    esac
    case "$1:$2:$3" in
        os:orbitos:.allium/bin/*|os:orbitos:.allium/scripts/*|os:orbitos:.allium/version.txt|\
        os:orbitos:.allium/config/*|os:orbitos:.allium/fonts/*|os:orbitos:.allium/images/*|\
        os:orbitos:.allium/locales/*|os:orbitos:.allium/licenses/*|os:orbitos:.allium/migrations/*|\
        os:orbitos:.allium/cores/*|os:orbitos:.tmp_update/bin/*|os:orbitos:.tmp_update/lib/*|\
        os:orbitos:.tmp_update/script/*|os:orbitos:RetroArch/retroarch) return 0 ;;
        emulator:*:RetroArch/.retroarch/cores/"$2"_libretro.so|emulator:*:RetroArch/.retroarch/info/"$2"_libretro.info) return 0 ;;
        *) return 1 ;;
    esac
}

# The publisher uses exactly the same ownership rules as apply.
if [ "$1" = allowed ]; then
    identifier "$3" && allowed "$2" "$3" "$4"
    exit $?
fi
[ -d "$ROOT" ] && [ ! -L "$base" ] || die "Invalid card root"

power() {
    percent=${BATTERY:-}
    if [ -z "$percent" ] && [ -x /customer/app/axp_test ]; then
        sample=$(/customer/app/axp_test)
        percent=$(echo "$sample" | sed -n 's/.*"battery"[ ]*:[ ]*\([0-9]*\).*/\1/p')
        CHARGING=$(echo "$sample" | sed -n 's/.*"charging"[ ]*:[ ]*\([0-9]*\).*/\1/p')
    fi
    case "${CHARGING:-0}" in 1|3) return 0 ;; esac
    case "$percent" in ''|*[!0-9]*) die "Cannot read battery" ;; esac
    [ "$percent" -ge 30 ] || die "Low battery. Charge to 30%."
}

sha() {
    if command -v sha256sum >/dev/null; then
        sha256sum < "$1"
    else
        shasum -a 256 < "$1"
    fi
}

extract() {
    if ! command -v miniunz >/dev/null; then
        unzip -p "$archive" "$1" > "$2" || die "Damaged download"
    else
        # The stock image bundles miniunz. Flatten a single named member
        # inside an empty directory, never extract an archive over the card.
        mkdir "$work/member"
        (cd "$work/member" && miniunz -e -o "$archive" "$1" </dev/null >/dev/null) || die "Damaged download"
        [ ! -L "$work/member/${1##*/}" ] && [ -f "$work/member/${1##*/}" ] || die "Missing file"
        mv "$work/member/${1##*/}" "$2"
        rmdir "$work/member"
    fi
}

# Snapshot before touching any core or save. The shared save directory is
# unsorted on OrbitOS. Each state directory comes from the emulator catalog.
snapshot() {
    stamp=$(date +%Y%m%d-%H%M%S)
    snapshot=$slot/saves-$stamp
    while [ -e "$snapshot" ]; do snapshot=$snapshot-x; done
    needed=$1
    while IFS= read -r dir; do
        safe "$dir" || die "Invalid save path"
        case "$dir" in Saves/CurrentProfile/saves|Saves/CurrentProfile/states|Saves/CurrentProfile/states/*) ;; *) die "Invalid save path" ;; esac
        [ -d "$ROOT/$dir" ] || continue
        links=$(find "$ROOT/$dir" -type l -print) || return 1
        [ -z "$links" ] || die "Linked save paths cannot be backed up"
        size=$(du -sk "$ROOT/$dir") || return 1
        needed=$((needed + ${size%%[!0-9]*}))
    done < "$journal/dirs"
    [ "$free" -ge "$needed" ] || return 1
    if [ "${2:-}" = goback ]; then rm -rf "$journal/copy" "$journal/rollback"; fi
    mkdir "$journal/copy" || return 1
    while IFS= read -r dir; do
        [ -d "$ROOT/$dir" ] || continue
        mkdir -p "$journal/copy/${dir%/*}" || return 1
        cp -R "$ROOT/$dir" "$journal/copy/$dir" || return 1
    done < "$journal/dirs"
    sync || return 1
}

# Only complete copies get a saves-* name. Publish by rename after the
# journal owns the copy, so a retry never snapshots a partial restore.
publish() {
    if [ -d "$journal/copy" ]; then
        mv "$journal/copy" "$slot/$(cat "$journal/$1")"
        sync
    fi
}

prune() {
    active=$slot/$(cat "$journal/snapshot")
    last=
    if [ -f "$journal/rollback" ]; then
        latest=$slot/$(cat "$journal/rollback")
    else
        latest=
    fi
    for backup in "$slot"/saves-*; do
        [ -d "$backup" ] && [ "$backup" != "$active" ] || continue
        if [ -n "$latest" ]; then
            [ "$backup" = "$latest" ] || rm -rf "$backup"
        else
            if [ -n "$last" ]; then rm -rf "$last"; fi
            last=$backup
        fi
    done
}

states() {
    tree=$1/Saves/CurrentProfile/states
    [ -d "$tree" ] || return 0
    find "$tree" -type f -name '*.state*' -print > "$journal/list"
    while IFS= read -r file; do
        relative=${file#"$1/"}
        live=$ROOT/$relative
        if [ "$2" = clear ]; then
            # A retry can encounter an old state already put back, or a
            # different state created since the copy. Only clear what we saved.
            if [ -f "$live" ] && cmp -s "$file" "$live"; then rm -f "$live"; fi
            continue
        fi
        [ ! -e "$live" ] || continue
        if [ -d "$journal/pending" ]; then
            game=${file##*/}
            save=Saves/CurrentProfile/saves/${game%.state*}.srm
            if [ -f "$ROOT/$save" ] && ! cmp -s "$saved/$save" "$ROOT/$save"; then continue; fi
        fi
        mkdir -p "${live%/*}"
        cp "$file" "$journal/state"
        mv -f "$journal/state" "$live"
    done < "$journal/list"
    sync
}

rollback() {
    reserve=20480
    if [ "$kind" = emulator ]; then reserve=102400; fi
    if [ "$kind" = emulator ] || [ "$1" = goback ]; then
        free=${FREE_KB:-$(df -Pk "$ROOT" | awk 'END {print $4}')}
    fi
    if [ "$1" = goback ]; then
        largest=0
        while IFS="$tab" read -r hash path; do
            [ -f "$slot/old/$path" ] || continue
            bytes=$(wc -c < "$slot/old/$path")
            if [ "$bytes" -gt "$largest" ]; then largest=$bytes; fi
        done < "$journal/paths"
        reserve=$((reserve + (largest + 1023) / 1024))
        if [ "$kind" = emulator ]; then
            saved=$slot/$(cat "$journal/snapshot")
            [ -d "$saved" ] || die "Missing save backup"
            tree=$saved/Saves/CurrentProfile/states
            if [ -d "$journal/incompatible" ] && [ -d "$tree" ]; then
                size=$(du -sk "$tree")
                reserve=$((reserve + ${size%%[!0-9]*}))
            fi
        fi
        [ "$free" -ge "$reserve" ] || die "Not enough free space"
    fi
    if [ "$kind" = emulator ]; then
        if [ "$1" = boot ]; then rm -rf "$journal/copy" "$journal/rollback"; fi
        if snapshot "$reserve" "$1"; then
            printf '%s\n' "${snapshot##*/}" | tee "$journal/rollback" >/dev/null
        else
            rm -rf "$journal/copy"
            [ "$1" = boot ] || die "Not enough free space for save backup"
        fi
    fi
    sync
    mkdir "$journal/restoring"
    sync
    restore
}

# The journal and a complete backup are durable before the first replacement.
# Until 'pending' is durable, any boot repeats rollback, including after a
# second interruption partway through rollback.
restore() {
    rm -rf "$slot/new"
    if [ -f "$journal/rollback" ]; then
        publish rollback
    elif [ -f "$journal/snapshot" ]; then
        publish snapshot
    fi
    if [ -d "$journal/incompatible" ] && { [ ! -d "$journal/pending" ] || [ -f "$journal/rollback" ]; }; then
        saved=$slot/$(cat "$journal/snapshot")
        case "${saved##*/}" in saves-*) ;; *) die "Invalid backup" ;; esac
        [ -d "$saved" ] || die "Missing save backup"
        if [ -f "$journal/rollback" ]; then
            states "$slot/$(cat "$journal/rollback")" clear
        fi
        states "$saved" restore
    fi
    while IFS="$tab" read -r hash path; do
        allowed "$kind" "$name" "$path" || die "Invalid journal"
        if [ -f "$slot/old/$path" ]; then
            cp -p "$slot/old/$path" "$journal/restore"
            mv -f "$journal/restore" "$ROOT/$path"
        elif [ -d "$journal/absent/$path" ]; then
            rm -f "$ROOT/$path"
        else
            die "Incomplete backup"
        fi
    done < "$journal/paths"
    sync
    if [ ! -d "$journal/confirmed" ]; then
        printf '%s\t%s\t%s\n' "$name" "$(cat "$journal/version")" "$(cat "$journal/previous")" | tee "$journal/undone" >/dev/null
        mv -f "$journal/undone" "$base/undone"
    elif [ -f "$journal/rollback" ]; then
        prune
    fi
    sync
    mv "$journal" "$slot/restored"
    sync
    rm -rf "$slot/restored" "$slot/old"
}

apply() {
    power
    archive=$1
    case "$archive" in /*) ;; *) archive=$PWD/$archive ;; esac
    [ -f "$archive" ] && [ ! -L "$archive" ] || die "Missing download"
    bytes=$(wc -c < "$archive")
    [ "$bytes" -gt 0 ] || die "Empty download"
    free=${FREE_KB:-$(df -Pk "$ROOT" | awk 'END {print $4}')}
    case "$archive" in "$ROOT"/*) free=$((free + (bytes + 1023) / 1024)) ;; esac
    required=$(( ((bytes + 1023) / 1024) * 3 + 102400 ))
    [ "$free" -ge "$required" ] || die "Not enough free space"
    mkdir -p "$base"
    for active in "$base"/*/journal; do
        [ ! -d "$active" ] || [ -d "$active/confirmed" ] || die "Restart to finish update"
    done
    work=$base/.unpack
    # Until publication the staging area is disposable. Keep the active journal
    # if apply fails after a live replacement.
    stage=
    trap 'rm -rf "$work"; if [ -n "$stage" ]; then rm -rf "$stage" "$slot/preparing"; fi' EXIT
    rm -rf "$work"
    mkdir "$work"
    extract manifest.tsv "$work/manifest"
    IFS="$tab" read -r format kind name version extra < "$work/manifest"
    [ "$format" = 1 ] && [ -z "$extra" ] && identifier "$name" || die "Invalid manifest"
    case "$(printf '%s' "$name" | tr 'A-Z' 'a-z')" in
        orbitos) [ "$name" = orbitos ] || die "Invalid name" ;;
    esac
    case "$kind:$name" in os:orbitos) ;; emulator:orbitos|*:download) die "Invalid name" ;;
        emulator:*) ;; *) die "Invalid package type" ;; esac
    case "$version" in ''|*[!a-zA-Z0-9.+-]*) die "Invalid version" ;; esac
    [ "$kind:$name:$version" = "${EXPECTED:-$kind:$name:$version}" ] || die "Wrong package version or core"
    slot=$base/$name
    [ ! -L "$slot" ] || die "Invalid update folder"
    mkdir -p "$slot"
    stage=$slot/new
    journal=$slot/preparing
    rm -rf "$stage" "$journal" "$slot/restored"
    mkdir "$stage" "$journal"
    tail -n +2 "$work/manifest" > "$journal/paths"
    [ -z "$(tail -c 1 "$work/manifest")" ] || die "Truncated manifest"
    [ -s "$journal/paths" ] || die "Empty package"
    # BusyBox 1.20 does not read \t in -F.
    awk -F "$tab" 'NF != 2 || length($1) != 64 || $1 ~ /[^0-9a-f]/ || seen[tolower($2)]++ {exit 1}' "$journal/paths" || die "Bad file list"
    core=
    while IFS="$tab" read -r hash path; do
        allowed "$kind" "$name" "$path" || die "Protected path"
        [ ! -d "$ROOT/$path" ] || die "Directory in the way"
        mkdir -p "$stage/${path%/*}"
        extract "files/$path" "$stage/$path"
        digest=$(sha "$stage/$path")
        [ "${digest%% *}" = "$hash" ] || die "Damaged update file"
        case "$path" in
            */cores/*.so) core=$hash ;;
            .allium/bin/*|.allium/scripts/*|.tmp_update/bin/*|.tmp_update/script/*|RetroArch/retroarch) chmod +x "$stage/$path" ;;
        esac
    done < "$journal/paths"
    if [ "$kind" = os ]; then
        [ "$(cat "$stage/.allium/version.txt")" = "$version" ] || die "Wrong OS version"
    else
        [ -n "$core" ] && [ "$core" = "${CORE_SHA:-$core}" ] || die "Wrong core digest"
        printf '%s\n' Saves/CurrentProfile/saves | tee "$journal/dirs" >/dev/null
        printf '%s\n' "${STATE_DIRS:-Saves/CurrentProfile/states}" | tee -a "$journal/dirs" >/dev/null
        [ "${STATES_COMPATIBLE:-1}" = 1 ] || mkdir "$journal/incompatible"
        snapshot "$required" || die "Not enough space for save backup"
        printf '%s\n' "${snapshot##*/}" | tee "$journal/snapshot" >/dev/null
    fi
    printf '%s\n' "$version" | tee "$journal/version" >/dev/null
    previous=${INSTALLED_VERSION:-unknown}
    if [ "$previous" = unknown ] && [ -f "$ROOT/.allium/version.txt" ] && [ "$kind" = os ]; then
        previous=$(cat "$ROOT/.allium/version.txt")
    fi
    printf '%s\n' "$previous" | tee "$journal/previous" >/dev/null
    while IFS="$tab" read -r hash path; do
        if [ -f "$ROOT/$path" ]; then
            mkdir -p "$journal/old/${path%/*}"
            cp -p "$ROOT/$path" "$journal/old/$path"
            cmp -s "$ROOT/$path" "$journal/old/$path" || die "Backup failed"
        else
            mkdir -p "$journal/absent/${path%/*}"
            mkdir -p "$ROOT/${path%/*}"
            mkdir "$journal/absent/$path"
        fi
    done < "$journal/paths"
    if [ -d "$slot/journal" ]; then
        mv "$slot/journal" "$slot/restored"
    fi
    rm -rf "$work" "$slot/restored" "$slot/old"
    if [ -d "$journal/old" ]; then
        mv "$journal/old" "$slot/old"
    fi
    sync
    mv "$journal" "$slot/journal"
    journal=$slot/journal
    sync
    if [ "$kind" = emulator ]; then
        publish snapshot
        if [ -d "$journal/incompatible" ]; then
            states "$slot/$(cat "$journal/snapshot")" clear
        fi
    fi
    while IFS="$tab" read -r hash path; do
        mv -f "$stage/$path" "$ROOT/$path" || {
            restore
            die "Install failed. Previous files restored."
        }
    done < "$journal/paths"
    sync
    mkdir "$journal/pending" || {
        restore
        die "Not enough free space"
    }
    sync
}

case "$1" in
    apply) apply "$2" ;;
    boot|confirm|goback)
        if [ "$1" = boot ]; then
            [ -L "$base/download.zip" ] || rm -f "$base/download.zip"
            [ -L "$base/.unpack" ] || rm -rf "$base/.unpack"
            for slot in "$base"/*; do
                [ -d "$slot" ] && [ ! -L "$slot" ] || continue
                rm -rf "$slot/preparing" "$slot/new"
                # Without a journal nothing owns the old files any more.
                [ -e "$slot/journal" ] || rm -rf "$slot/old" "$slot/restored"
            done
        fi
        for journal in "$base"/*/journal; do
            [ -d "$journal" ] || continue
            [ ! -L "$journal" ] && [ ! -L "${journal%/*}" ] || continue
            slot=${journal%/*}
            name=${slot##*/}
            identifier "$name" || continue
            kind=os
            [ "$name" = orbitos ] || kind=emulator
            case "$1" in
                boot)
                    if [ -d "$journal/restoring" ] || [ ! -d "$journal/pending" ]; then
                        restore
                    elif [ -d "$journal/confirmed" ]; then
                        if [ -d "$journal/copy" ]; then rm -rf "$journal/copy" "$journal/rollback"; fi
                        continue
                    elif [ -d "$journal/tried" ]; then
                        rollback boot
                    else
                        mkdir "$journal/tried"
                        sync
                    fi ;;
                confirm)
                    if [ -d "$journal/tried" ] && [ ! -d "$journal/confirmed" ] && [ ! -d "$journal/restoring" ]; then
                        mkdir "$journal/confirmed"
                        sync
                        rm -f "$base/undone"
                        if [ "$kind" = emulator ]; then prune; fi
                        sync
                    fi ;;
                goback)
                    [ "$name" = "$2" ] || continue
                    [ -d "$journal/confirmed" ] || die "Update still pending"
                    power
                    if [ -d "$journal/restoring" ]; then restore; else rollback goback; fi
                    exit 0 ;;
            esac
        done
        [ "$1" != goback ] || die "No previous version" ;;
    *) die "Use apply ZIP, boot, confirm or goback NAME" ;;
esac
