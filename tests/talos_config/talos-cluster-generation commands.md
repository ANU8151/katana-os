## Step 1: Store your node IP addresses in a variable
```sh
export CONTROL_PLANE_IP=<your-control-plane-ip>
```

## Step 2: Learn about your installation disks
```sh
talosctl get disks --insecure --nodes $CONTROL_PLANE_IP
export DISK_NAME=<control_plane_disk_name>
```

## Step 3: Generate cluster configuration
```sh
export CLUSTER_NAME=<cluster_name>
talosctl gen config $CLUSTER_NAME https://$CONTROL_PLANE_IP:6443 --install-disk /dev/$DISK_NAME
```

## Step 4: Apply configurations
```sh
talosctl apply-config --insecure --nodes $CONTROL_PLANE_IP --file controlplane.yaml
```

## Step 5: Set your endpoints
```sh
talosctl --talosconfig=./talosconfig config endpoints $CONTROL_PLANE_IP
```

## Step 6: Bootstrap your etcd cluster
```sh
talosctl bootstrap --nodes $CONTROL_PLANE_IP --talosconfig=./talosconfig
```
