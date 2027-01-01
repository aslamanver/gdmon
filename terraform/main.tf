# Enable required APIs
resource "google_project_service" "apis" {
  for_each = toset([
    "compute.googleapis.com",
    "iap.googleapis.com"
  ])

  service            = each.value
  disable_on_destroy = false
}

# Create VPC
resource "google_compute_network" "network" {
  name                    = "windows-network"
  auto_create_subnetworks = false

  depends_on = [google_project_service.apis]
}

# Create subnet
resource "google_compute_subnetwork" "subnet" {
  name          = "windows-subnet"
  ip_cidr_range = "10.0.0.0/24"
  network       = google_compute_network.network.id
}

# Allow Remote Desktop through Google IAP
resource "google_compute_firewall" "rdp" {
  name    = "windows-allow-rdp"
  network = google_compute_network.network.id

  allow {
    protocol = "tcp"
    ports    = ["3389"]
  }

  source_ranges = ["35.235.240.0/20"]
  target_tags   = ["windows-server"]
}

# Keep the original RDP rule intact when upgrading an existing deployment.
resource "google_compute_firewall" "ssh" {
  name          = "windows-allow-ssh"
  network       = google_compute_network.network.id
  source_ranges = ["35.235.240.0/20"]
  target_tags   = ["windows-server"]

  allow {
    protocol = "tcp"
    ports    = ["22"]
  }
}

# Windows Server with Desktop Experience for both RDP and SSH.
resource "google_compute_instance" "windows" {
  name         = "windows-server"
  machine_type = "e2-standard-4"
  allow_stopping_for_update = true
  tags         = ["windows-server"]

  metadata = {
    enable-windows-ssh            = "TRUE"
    sysprep-specialize-script-cmd = "googet -noconfirm=true install google-compute-engine-ssh"

    # Existing VMs skip Sysprep. Install on the next boot if still missing.
    windows-startup-script-cmd = <<-CMD
      @echo off
      googet installed | findstr /I /C:"google-compute-engine-ssh" >nul
      if not errorlevel 1 exit /b 0
      googet -noconfirm=true install google-compute-engine-windows && googet -noconfirm=true install google-compute-engine-ssh
    CMD
  }

  # Preserve keys managed by gcloud when Terraform updates other metadata.
  lifecycle {
    ignore_changes = [metadata["ssh-keys"], metadata["windows-keys"]]
  }

  boot_disk {
    auto_delete = true

    initialize_params {
      image = "windows-cloud/windows-2022"
      size  = 50
      type  = "pd-balanced"
    }
  }

  network_interface {
    subnetwork = google_compute_subnetwork.subnet.id

    # Ephemeral public IP for outbound internet access.
    access_config {}
  }
}

# Runs on the Mac during creation or replacement of this helper.
# The first apply also resets the password if gdmon already exists.
resource "terraform_data" "windows_password" {
  triggers_replace = google_compute_instance.windows.instance_id

  provisioner "local-exec" {
    interpreter = ["/bin/bash", "-c"]
    environment = {
      VM_NAME    = google_compute_instance.windows.name
      VM_PROJECT = google_compute_instance.windows.project
      VM_ZONE    = google_compute_instance.windows.zone
    }

    command = <<-EOT
      set -euo pipefail
      command -v gcloud >/dev/null
      command -v pbcopy >/dev/null

      # Early guest-agent messages can precede the end of Windows setup.
      # Older machines may no longer have the completion line in serial logs.
      echo "Waiting for Windows setup to finish..."
      deadline=$((SECONDS + 180))
      while (( SECONDS < deadline )); do
        log=$(gcloud compute instances get-serial-port-output "$VM_NAME" \
          --project="$VM_PROJECT" --zone="$VM_ZONE" --port=1 --quiet)
        if grep -Fiq 'Instance setup finished' <<< "$log"; then
          break
        fi
        sleep 15
      done
      unset log

      # Capture stdout separately so the password never appears in Terraform logs.
      err=$(mktemp)
      trap 'rm -f "$err"' EXIT
      for attempt in 1 2 3 4 5; do
        if password=$(gcloud compute reset-windows-password "$VM_NAME" \
          --project="$VM_PROJECT" --zone="$VM_ZONE" --user=gdmon \
          --quiet --format='value(password)' 2>"$err"); then
          break
        fi
        if (( attempt == 5 )) || ! grep -Fiq 'instance may not be ready for use' "$err"; then
          cat "$err" >&2
          exit 1
        fi
        echo "Windows is still initializing. Retrying in 30 seconds..."
        sleep 30
      done
      if [[ -z "$password" ]]; then
        echo "No Windows password returned." >&2
        exit 1
      fi
      printf '%s' "$password" | pbcopy
      unset password
      echo "Password for gdmon copied to your Mac clipboard. Save it securely."
    EOT
  }
}
