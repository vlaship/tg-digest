.PHONY: update restart stop logs cfg update-agents u r s l c t

# Take the new image from CI, start it, follow the logs.
update:
	docker compose pull
	docker compose up -d
	docker compose logs -f

# Restart the container (it reads data/config.toml again), follow the logs.
restart:
	docker compose restart tg-digest
	docker compose logs -f

# Stop the container and keep it.
stop:
	docker compose stop

# Follow the logs.
logs:
	docker compose logs -f

# Edit the config. Run `make restart` after it.
cfg:
	nano data/config.toml

# Install or update agent CLIs into the data volume (waits for agents.lock).
update-agents:
	docker compose run --rm tg-digest agents update

# Short names.
u: update
r: restart
s: stop
l: logs
c: cfg
t: update-agents
