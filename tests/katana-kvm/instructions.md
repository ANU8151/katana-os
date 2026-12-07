# Katana OS — KVM Test Setup

Mirrors the Talos Linux KVM setup.  Uses a libvirt bridge network so the VM
gets a real IP directly accessible from the host — no QEMU slirp port-forwarding
needed, and `virtio-net` works correctly with mTLS.

---

## Step 1: Build the ISO

```sh
make -C build iso
```

## Step 2: Define the bridge network

```sh
virsh net-define tests/katana-kvm/katana-net.xml
virsh net-start katana-net
virsh net-autostart katana-net
```

Verify:

```sh
virsh net-info katana-net
```

## Step 3: Create the state disk

```sh
qemu-img create -f qcow2 /tmp/katana-state.qcow2 4G
```

## Step 4: Boot the node

```sh
virt-install \
  --virt-type kvm \
  --name katana-node-1 \
  --ram 2048 \
  --vcpus 2 \
  --disk path=/tmp/katana-state.qcow2,bus=virtio,format=qcow2 \
  --cdrom build/dist/katana.iso \
  --os-variant linux2022 \
  --network network=katana-net \
  --boot cdrom,hd \
  --noautoconsole
```

## Step 5: Get the node IP

```sh
export NODE_IP=$(virsh domifaddr katana-node-1 | grep -oE '[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+' | head -1)
echo "Node IP: $NODE_IP"
```

Wait ~30 s for the node to finish PKI bootstrap before proceeding.

## Step 6: Bootstrap trust — fetch CA cert

```sh
katanactl machine bootstrap --node $NODE_IP --out /tmp/katana-ca.crt
```

Verify the SHA-256 fingerprint printed above matches the one shown in the node
dashboard (visible on tty0 or via `virsh console katana-node-1`).

## Step 7: Issue a client certificate

```sh
katanactl machine issue-cert \
  --node $NODE_IP \
  --client-id ops \
  --role os:admin \
  --out-dir ~/.katana/ops
```

This connects to the maintenance endpoint (port 50000, no mTLS) and writes:
- `~/.katana/ops/client.crt`
- `~/.katana/ops/client.key`
- `~/.katana/ops/ca.crt`

## Step 8: Verify mTLS access

```sh
katanactl \
  --node https://$NODE_IP:50051 \
  --ca  ~/.katana/ops/ca.crt \
  --cert ~/.katana/ops/client.crt \
  --key  ~/.katana/ops/client.key \
  machine version
```

## Step 9 (optional): Persist in kataconfig

```sh
katanactl ctx add ops \
  https://$NODE_IP:50051 \
  --ca   ~/.katana/ops/ca.crt \
  --cert ~/.katana/ops/client.crt \
  --key  ~/.katana/ops/client.key

katanactl ctx use ops
katanactl machine version   # no flags needed
```

---

## Cleanup

```sh
virsh destroy katana-node-1
virsh undefine katana-node-1 --remove-all-storage
rm -f /tmp/katana-state.qcow2
```

Remove network (optional):

```sh
virsh net-destroy katana-net
virsh net-undefine katana-net
```
