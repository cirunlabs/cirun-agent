#!/usr/bin/env bash
# Install qemu + docker CLI + lima + colima and boot a colima docker VM
# on a GitHub-hosted macOS runner. Meant to run in the background while
# the agent builds:
#
#   start-colima.sh <status-file>   (run from the repository root)
#
# Writes the exit code to <status-file> when done (success or not).
#
# Hosted macOS runners do not expose Hypervisor.framework, so qemu cannot
# use hvf and the guest runs under TCG (software emulation). The guest
# uses the host's own architecture: translating arm64 to arm64 avoids the
# cost of emulating x86_64 (its memory ordering and flags) on arm64. lima picks `accel=hvf` for any same-arch
# guest on macOS, with no option to turn it off, so qemu is called
# through a wrapper that swaps `accel=hvf` for `accel=tcg`
# ($QEMU_SYSTEM_<ARCH> is lima's documented override for the qemu binary).
#
# colima restarts the whole VM on first start when `docker info` fails
# for the VM user (its ssh session predates the docker group
# membership), which under TCG costs a second full boot. A lima
# provision script makes the docker socket usable by any VM user, so
# that check passes and the restart does not happen. The VM only lives
# for this job.
set -euo pipefail

status_file="$1"
trap 'echo $? > "$status_file"' EXIT

ts() { date -u +%H:%M:%S; }
echo "$(ts) installing qemu and the docker CLI"
export HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_CLEANUP=1 HOMEBREW_NO_ENV_HINTS=1
brew install qemu docker

case "$(uname -m)" in
  arm64)
    GUEST_ARCH=aarch64
    LIMA_TAR=lima-1.2.3-Darwin-arm64.tar.gz
    LIMA_SHA=88751b3abc92bc6fefe9686a34d49ac5be32841a1e2d2b9b3fe7e1f87b9dbb46
    COLIMA_BIN=colima-Darwin-arm64
    COLIMA_SHA=30668c5a7d6ebff5886704fbc1f0da28d62620abd35270d02a4025d7a530f5c6
    ;;
  x86_64)
    GUEST_ARCH=x86_64
    LIMA_TAR=lima-1.2.3-Darwin-x86_64.tar.gz
    LIMA_SHA=ec998cc0e1ce5c49232843c019b16165ada60034cea06a4d39442c156d431d7d
    COLIMA_BIN=colima-Darwin-x86_64
    COLIMA_SHA=ad978c385fd957b568aeca7775110643ab6e3899e393b2df6540f971aad2963e
    ;;
  *) echo "unsupported host arch $(uname -m)"; exit 1 ;;
esac

echo "$(ts) installing lima 1.2.3 and colima 0.8.4"
tmp=$(mktemp -d)
(
  cd "$tmp"
  curl -fsSLO "https://github.com/lima-vm/lima/releases/download/v1.2.3/$LIMA_TAR"
  echo "$LIMA_SHA  $LIMA_TAR" | shasum -a 256 -c -
  sudo tar -C /usr/local -xzf "$LIMA_TAR"
  curl -fsSLO "https://github.com/abiosoft/colima/releases/download/v0.8.4/$COLIMA_BIN"
  echo "$COLIMA_SHA  $COLIMA_BIN" | shasum -a 256 -c -
  sudo install -m 0755 "$COLIMA_BIN" /usr/local/bin/colima
)

# qemu wrapper: lima finds the firmware at <wrapper dir>/../share/qemu,
# so the wrapper's prefix links share/ to the real qemu's.
brew_prefix=$(brew --prefix)
wrap="$RUNNER_TEMP/qemu-tcg"
mkdir -p "$wrap/bin"
ln -sfn "$brew_prefix/share" "$wrap/share"
# `-cpu host` (lima's choice for a same-arch guest) needs hvf as well;
# under TCG, `max` with QEMU's own pointer-auth algorithm is faster than
# with the architected one (QEMU docs, "pauth-impdef"). colima's
# --cpu-type does not reach lima 1.2.3 (it ignores the field), so the
# wrapper swaps it too.
cpu_max=max
[ "$GUEST_ARCH" = aarch64 ] && cpu_max='max,pauth-impdef=on'
cat > "$wrap/bin/qemu-system-$GUEST_ARCH" <<EOF
#!/bin/bash
args=()
prev=
for a in "\$@"; do
  if [ "\$prev" = -cpu ] && [ "\$a" = host ]; then
    a=$cpu_max
  fi
  args+=("\${a//accel=hvf/accel=tcg}")
  prev=\$a
done
exec "$brew_prefix/bin/qemu-system-$GUEST_ARCH" "\${args[@]}"
EOF
chmod +x "$wrap/bin/qemu-system-$GUEST_ARCH"
arch_upper=$(echo "$GUEST_ARCH" | tr '[:lower:]' '[:upper:]')
export "QEMU_SYSTEM_$arch_upper=$wrap/bin/qemu-system-$GUEST_ARCH"

mkdir -p "$HOME/.colima/_lima/_config"
cat > "$HOME/.colima/_lima/_config/override.yaml" <<'EOF'
provision:
  - mode: system
    script: |
      #!/bin/sh
      set -eu
      mkdir -p /etc/systemd/system/docker.socket.d
      printf '[Socket]\nSocketMode=0666\n' > /etc/systemd/system/docker.socket.d/ci-socket-mode.conf
      systemctl daemon-reload
      if [ -S /run/docker.sock ]; then chmod 0666 /run/docker.sock; fi
EOF

echo "$(ts) starting colima ($GUEST_ARCH guest, TCG)"
colima start --vm-type=qemu --arch="$GUEST_ARCH" \
  --cpu 2 --memory 4 --runtime docker
echo "$(ts) colima ready"
docker version
docker info

# The agent's `docker run` would pull the runner image when the inner
# job arrives; pulling it here overlaps that with the build.
images=$(sed -n 's/^ *machine_image: *"\(.*\)"/\1/p' .cirun.yml | sort -u)
test -n "$images"
for image in $images; do
  echo "$(ts) pulling $image"
  docker pull "$image"
done
echo "$(ts) done"
