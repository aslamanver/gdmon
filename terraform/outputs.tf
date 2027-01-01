# Display external IP
output "external_ip" {
  value = google_compute_instance.windows.network_interface[0].access_config[0].nat_ip
}

# Display internal IP
output "internal_ip" {
  value = google_compute_instance.windows.network_interface[0].network_ip
}

output "rdp_tunnel" {
  description = "Run this command on your Mac and leave the terminal open."
  value       = "gcloud compute start-iap-tunnel ${google_compute_instance.windows.name} 3389 --project=${google_compute_instance.windows.project} --zone=${google_compute_instance.windows.zone} --local-host-port=127.0.0.1:13389"
}

output "ssh" {
  description = "Run this command on your Mac for an SSH session through IAP."
  value       = "gcloud compute ssh gdmon@${google_compute_instance.windows.name} --project=${google_compute_instance.windows.project} --zone=${google_compute_instance.windows.zone} --tunnel-through-iap"
}

output "reset_password" {
  description = "Reset Windows administrator password."
  value       = "gcloud compute reset-windows-password ${google_compute_instance.windows.name} --project=${google_compute_instance.windows.project} --zone=${google_compute_instance.windows.zone} --user=gdmon"
}
