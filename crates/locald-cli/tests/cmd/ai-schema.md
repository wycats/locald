# locald config schema

````console
$ locald config schema
{
  "$defs": {
    "ExecServiceConfig": {
      "description": "Configuration for a generic executable service./n/n# Example/n```toml/ncommand = /"npm start/"/n```",
      "properties": {
        "command": {
          "description": "The command to run to start the service.",
          "type": [
            "string",
            "null"
          ]
        },
        "depends_on": {
          "description": "List of services that must be started before this one.",
          "items": {
            "type": "string"
          },
          "type": "array"
        },
        "domains": {
          "description": "Relative domain claims for this service./n/n`@` claims the project-instance root, `*` claims one direct subdomain/nlabel beneath a `<name>.localhost` project-instance root, plain values/nclaim exact relative names, and a leftmost `*.` claims exactly one/nrelative DNS label. When omitted, locald preserves its conventional/nservice-domain mapping. The first exact claim is the service's/ncanonical semantic origin.",
          "items": {
            "type": "string"
          },
          "type": [
            "array",
            "null"
          ]
        },
        "env": {
          "additionalProperties": {
            "type": "string"
          },
          "description": "Environment variables to pass to the service.",
          "type": "object"
        },
        "generated": {
          "additionalProperties": {
            "$ref": "#/$defs/GeneratedFileConfig"
          },
          "description": "Runtime JSON or JSONC files generated for this service./n/nGenerated files are materialized in the owning project instance's/nlocald data directory. Their replacements may reference only this/nservice's primary port and declared named listeners.",
          "type": "object"
        },
        "health_check": {
          "anyOf": [
            {
              "$ref": "#/$defs/HealthCheckConfig"
            },
            {
              "type": "null"
            }
          ],
          "description": "Optional command to run to check if the service is healthy./nIf not provided, locald will attempt to infer a health check (Docker, Notify, or TCP)."
        },
        "listeners": {
          "description": "Additional process-owned listeners that locald allocates dynamically./n/nThese listeners are private runtime bindings. They do not claim/ndomains and are exposed to the owning service only through explicit/n`${services.<service>.listeners.<listener>.port}` interpolation.",
          "items": {
            "type": "string"
          },
          "type": "array"
        },
        "open_path": {
          "anyOf": [
            {
              "$ref": "#/$defs/OpenPath"
            },
            {
              "type": "null"
            }
          ],
          "description": "Browser destination within this service's origin. Does not affect routing,/nhealth probes, or process identity. Omission opens the origin root."
        },
        "port": {
          "description": "The port the service listens on. If None, locald will assign a port and pass it via PORT env var.",
          "format": "uint16",
          "maximum": 65535,
          "minimum": 0,
          "type": [
            "integer",
            "null"
          ]
        },
        "stop_signal": {
          "description": "The signal to send to stop the service. Defaults to /"SIGTERM/".",
          "type": [
            "string",
            "null"
          ]
        },
        "workdir": {
          "description": "Working directory for the command. Defaults to the project root.",
          "type": [
            "string",
            "null"
          ]
        }
      },
      "type": "object"
    },
    "GeneratedFileConfig": {
      "description": "One JSON or JSONC file generated for a host exec or worker service.",
      "properties": {
        "project_path": {
          "description": "Optional project-relative JSON or JSONC path where the rendered file is/nprojected for tools that require a package-local configuration file./n/nThe private generated file remains the canonical interpolation result./nlocald owns the projection for the lifetime of the service instance and/nnever adopts or overwrites a pre-existing project file.",
          "type": [
            "string",
            "null"
          ]
        },
        "replace": {
          "additionalProperties": true,
          "description": "Existing JSON Pointer targets and their replacement values.",
          "type": "object"
        },
        "source": {
          "description": "Project-relative source JSON or JSONC file.",
          "type": "string"
        }
      },
      "required": [
        "source"
      ],
      "type": "object"
    },
    "HealthCheckConfig": {
      "anyOf": [
        {
          "description": "A shell command to run.",
          "type": "string"
        },
        {
          "$ref": "#/$defs/ProbeConfig",
          "description": "A structured probe configuration."
        }
      ],
      "description": "Configuration for service health checks./n/n# Example/n```toml/nhealth_check = { type = /"http/", path = /"/health/" }/n# OR/nhealth_check = /"curl -f http://localhost:3000/health/"/n```"
    },
    "OpenPath": {
      "description": "An origin-relative browser destination, independent of a health-check URL.",
      "type": "string"
    },
    "PostgresServiceConfig": {
      "description": "Configuration for a managed Postgres service./n/n# Example/n```toml/ntype = /"postgres/"/nversion = /"15/"/n```",
      "properties": {
        "depends_on": {
          "description": "List of services that must be started before this one.",
          "items": {
            "type": "string"
          },
          "type": "array"
        },
        "domains": {
          "description": "Relative domain claims for this service./n/n`@` claims the project-instance root, `*` claims one direct subdomain/nlabel beneath a `<name>.localhost` project-instance root, plain values/nclaim exact relative names, and a leftmost `*.` claims exactly one/nrelative DNS label. When omitted, locald preserves its conventional/nservice-domain mapping. The first exact claim is the service's/ncanonical semantic origin.",
          "items": {
            "type": "string"
          },
          "type": [
            "array",
            "null"
          ]
        },
        "env": {
          "additionalProperties": {
            "type": "string"
          },
          "description": "Environment variables to pass to the service.",
          "type": "object"
        },
        "health_check": {
          "anyOf": [
            {
              "$ref": "#/$defs/HealthCheckConfig"
            },
            {
              "type": "null"
            }
          ],
          "description": "Optional command to run to check if the service is healthy./nIf not provided, locald will attempt to infer a health check (Docker, Notify, or TCP)."
        },
        "open_path": {
          "anyOf": [
            {
              "$ref": "#/$defs/OpenPath"
            },
            {
              "type": "null"
            }
          ],
          "description": "Browser destination within this service's origin. Does not affect routing,/nhealth probes, or process identity. Omission opens the origin root."
        },
        "port": {
          "description": "The port the service listens on. If None, locald will assign a port and pass it via PORT env var.",
          "format": "uint16",
          "maximum": 65535,
          "minimum": 0,
          "type": [
            "integer",
            "null"
          ]
        },
        "stop_signal": {
          "description": "The signal to send to stop the service. Defaults to /"SIGTERM/".",
          "type": [
            "string",
            "null"
          ]
        },
        "version": {
          "description": "The version of Postgres to use. Defaults to stable.",
          "type": [
            "string",
            "null"
          ]
        }
      },
      "type": "object"
    },
    "ProbeConfig": {
      "description": "Configuration for a health check probe./n/n# Example/n```toml/ntype = /"http/"/npath = /"/health/"/ninterval = 5/n```",
      "properties": {
        "command": {
          "default": null,
          "description": "The command to run (for Command probes).",
          "type": [
            "string",
            "null"
          ]
        },
        "interval": {
          "default": null,
          "description": "The interval between checks in seconds. Defaults to 1 second.",
          "format": "uint64",
          "minimum": 0,
          "type": [
            "integer",
            "null"
          ]
        },
        "path": {
          "default": null,
          "description": "The path to check (for HTTP probes).",
          "type": [
            "string",
            "null"
          ]
        },
        "timeout": {
          "default": null,
          "description": "The timeout for each check in seconds. Defaults to 5 seconds.",
          "format": "uint64",
          "minimum": 0,
          "type": [
            "integer",
            "null"
          ]
        },
        "type": {
          "$ref": "#/$defs/ProbeType",
          "description": "The type of probe to perform."
        }
      },
      "required": [
        "type"
      ],
      "type": "object"
    },
    "ProbeType": {
      "description": "The type of health check probe./n/n# Example/n```toml/ntype = /"http/"/n```",
      "oneOf": [
        {
          "const": "http",
          "description": "An HTTP GET request.",
          "type": "string"
        },
        {
          "const": "tcp",
          "description": "A TCP connection attempt.",
          "type": "string"
        },
        {
          "const": "command",
          "description": "A shell command execution.",
          "type": "string"
        }
      ]
    },
    "ProjectConfig": {
      "description": "Configuration specific to the project identity./n/nThe `name` is required and influences default domains and identifiers./n/n# Example/n```toml/n[project]/nname = /"my-app/"/ndomain = /"myapp.localhost/"/n```",
      "properties": {
        "constellation": {
          "description": "The name of the constellation the project belongs to.",
          "type": [
            "string",
            "null"
          ]
        },
        "domain": {
          "description": "The domain to serve the project on. Defaults to `{name}.localhost`.",
          "type": [
            "string",
            "null"
          ]
        },
        "name": {
          "description": "The name of the project.",
          "type": "string"
        },
        "workspace": {
          "description": "The name of the workspace the project belongs to.",
          "type": [
            "string",
            "null"
          ]
        }
      },
      "required": [
        "name"
      ],
      "type": "object"
    },
    "PublishedHealthCheckConfig": {
      "additionalProperties": false,
      "description": "HTTP-only health configuration for one published service.",
      "properties": {
        "interval": {
          "default": 1,
          "description": "Seconds between probes. Defaults to one second.",
          "format": "uint64",
          "maximum": 60,
          "minimum": 1,
          "type": "integer"
        },
        "path": {
          "default": "/",
          "description": "Origin-relative path requested by locald. Defaults to `/`.",
          "type": "string"
        },
        "timeout": {
          "default": 5,
          "description": "Per-request timeout in seconds. Defaults to five seconds.",
          "format": "uint64",
          "maximum": 10,
          "minimum": 1,
          "type": "integer"
        },
        "type": {
          "$ref": "#/$defs/PublishedProbeType",
          "description": "The probe protocol. Version 1 accepts only HTTP."
        }
      },
      "required": [
        "type"
      ],
      "type": "object"
    },
    "PublishedProbeType": {
      "description": "Probe type accepted by a published service declaration.",
      "oneOf": [
        {
          "const": "http",
          "description": "An application-level HTTP GET.",
          "type": "string"
        }
      ]
    },
    "ServiceConfig": {
      "anyOf": [
        {
          "$ref": "#/$defs/TypedServiceConfig",
          "description": "A typed service configuration (e.g. Exec, Postgres, Worker)."
        },
        {
          "$ref": "#/$defs/ExecServiceConfig",
          "description": "An untyped exec service configuration shorthand (omitting `type = /"exec/"`).",
          "not": {
            "required": [
              "type"
            ]
          }
        }
      ],
      "description": "Configuration for a single service./n/nA service entry can either declare `type = /".../"` explicitly or omit `type`/nas shorthand for an `exec` service. Deserialization checks the discriminator/nfirst: once `type` is present, an invalid typed declaration cannot fall/nthrough to the untyped exec shorthand./n/n# Example/n```toml/n[services.web]/ncommand = /"npm start/"/n```"
    },
    "SiteServiceConfig": {
      "description": "Configuration for a managed site service./n/n# Example/n```toml/n[services.docs]/ntype = /"site/"/npath = /"./docs/"/nbuild = /"cargo doc/"/n```",
      "properties": {
        "build": {
          "default": "",
          "description": "The command to run to build the site.",
          "type": "string"
        },
        "depends_on": {
          "description": "List of services that must be started before this one.",
          "items": {
            "type": "string"
          },
          "type": "array"
        },
        "domains": {
          "description": "Relative domain claims for this service./n/n`@` claims the project-instance root, `*` claims one direct subdomain/nlabel beneath a `<name>.localhost` project-instance root, plain values/nclaim exact relative names, and a leftmost `*.` claims exactly one/nrelative DNS label. When omitted, locald preserves its conventional/nservice-domain mapping. The first exact claim is the service's/ncanonical semantic origin.",
          "items": {
            "type": "string"
          },
          "type": [
            "array",
            "null"
          ]
        },
        "env": {
          "additionalProperties": {
            "type": "string"
          },
          "description": "Environment variables to pass to the service.",
          "type": "object"
        },
        "health_check": {
          "anyOf": [
            {
              "$ref": "#/$defs/HealthCheckConfig"
            },
            {
              "type": "null"
            }
          ],
          "description": "Optional command to run to check if the service is healthy./nIf not provided, locald will attempt to infer a health check (Docker, Notify, or TCP)."
        },
        "open_path": {
          "anyOf": [
            {
              "$ref": "#/$defs/OpenPath"
            },
            {
              "type": "null"
            }
          ],
          "description": "Browser destination within this service's origin. Does not affect routing,/nhealth probes, or process identity. Omission opens the origin root."
        },
        "path": {
          "description": "The path to the directory to serve.",
          "type": "string"
        },
        "port": {
          "description": "The port the service listens on. If None, locald will assign a port and pass it via PORT env var.",
          "format": "uint16",
          "maximum": 65535,
          "minimum": 0,
          "type": [
            "integer",
            "null"
          ]
        },
        "stop_signal": {
          "description": "The signal to send to stop the service. Defaults to /"SIGTERM/".",
          "type": [
            "string",
            "null"
          ]
        }
      },
      "required": [
        "path"
      ],
      "type": "object"
    },
    "TypedServiceConfig": {
      "description": "Enum of supported typed service configurations./n/n# Example/n```toml/n[services.db]/ntype = /"postgres/"/nversion = /"15/"/n```",
      "oneOf": [
        {
          "$ref": "#/$defs/ExecServiceConfig",
          "description": "A generic executable service.",
          "properties": {
            "type": {
              "const": "exec",
              "type": "string"
            }
          },
          "required": [
            "type"
          ],
          "type": "object"
        },
        {
          "$ref": "#/$defs/PostgresServiceConfig",
          "description": "A managed Postgres database service.",
          "properties": {
            "type": {
              "const": "postgres",
              "type": "string"
            }
          },
          "required": [
            "type"
          ],
          "type": "object"
        },
        {
          "$ref": "#/$defs/WorkerServiceConfig",
          "description": "A background worker service.",
          "properties": {
            "type": {
              "const": "worker",
              "type": "string"
            }
          },
          "required": [
            "type"
          ],
          "type": "object"
        },
        {
          "$ref": "#/$defs/SiteServiceConfig",
          "description": "A managed site service.",
          "properties": {
            "type": {
              "const": "site",
              "type": "string"
            }
          },
          "required": [
            "type"
          ],
          "type": "object"
        },
        {
          "additionalProperties": false,
          "description": "A stable service identity fulfilled by an authenticated external publisher.",
          "properties": {
            "domains": {
              "description": "Optional relative domain claims. Omission preserves the conventional/nservice-domain mapping; an explicit list must contain an exact claim.",
              "items": {
                "type": "string"
              },
              "type": [
                "array",
                "null"
              ]
            },
            "health_check": {
              "anyOf": [
                {
                  "$ref": "#/$defs/PublishedHealthCheckConfig"
                },
                {
                  "type": "null"
                }
              ],
              "description": "Optional HTTP health policy. Omission uses `GET /` with locald defaults."
            },
            "type": {
              "const": "published",
              "type": "string"
            }
          },
          "required": [
            "type"
          ],
          "type": "object"
        }
      ]
    },
    "WorkerServiceConfig": {
      "description": "Configuration for a background worker service./n/n# Example/n```toml/n[services.worker]/ntype = /"worker/"/ncommand = /"bundle exec sidekiq/"/n```",
      "properties": {
        "command": {
          "description": "The command to run to start the worker.",
          "type": "string"
        },
        "depends_on": {
          "description": "List of services that must be started before this one.",
          "items": {
            "type": "string"
          },
          "type": "array"
        },
        "domains": {
          "description": "Relative domain claims for this service./n/n`@` claims the project-instance root, `*` claims one direct subdomain/nlabel beneath a `<name>.localhost` project-instance root, plain values/nclaim exact relative names, and a leftmost `*.` claims exactly one/nrelative DNS label. When omitted, locald preserves its conventional/nservice-domain mapping. The first exact claim is the service's/ncanonical semantic origin.",
          "items": {
            "type": "string"
          },
          "type": [
            "array",
            "null"
          ]
        },
        "env": {
          "additionalProperties": {
            "type": "string"
          },
          "description": "Environment variables to pass to the service.",
          "type": "object"
        },
        "generated": {
          "additionalProperties": {
            "$ref": "#/$defs/GeneratedFileConfig"
          },
          "description": "Runtime JSON or JSONC files generated for this service./n/nGenerated files are materialized in the owning project instance's/nlocald data directory. Their replacements may reference only this/nservice's primary port and declared named listeners.",
          "type": "object"
        },
        "health_check": {
          "anyOf": [
            {
              "$ref": "#/$defs/HealthCheckConfig"
            },
            {
              "type": "null"
            }
          ],
          "description": "Optional command to run to check if the service is healthy./nIf not provided, locald will attempt to infer a health check (Docker, Notify, or TCP)."
        },
        "listeners": {
          "description": "Additional process-owned listeners that locald allocates dynamically./n/nThese listeners are private runtime bindings. They do not claim/ndomains and are exposed to the owning service only through explicit/n`${services.<service>.listeners.<listener>.port}` interpolation.",
          "items": {
            "type": "string"
          },
          "type": "array"
        },
        "open_path": {
          "anyOf": [
            {
              "$ref": "#/$defs/OpenPath"
            },
            {
              "type": "null"
            }
          ],
          "description": "Browser destination within this service's origin. Does not affect routing,/nhealth probes, or process identity. Omission opens the origin root."
        },
        "port": {
          "description": "The port the service listens on. If None, locald will assign a port and pass it via PORT env var.",
          "format": "uint16",
          "maximum": 65535,
          "minimum": 0,
          "type": [
            "integer",
            "null"
          ]
        },
        "stop_signal": {
          "description": "The signal to send to stop the service. Defaults to /"SIGTERM/".",
          "type": [
            "string",
            "null"
          ]
        },
        "workdir": {
          "description": "Working directory for the command. Defaults to the project root.",
          "type": [
            "string",
            "null"
          ]
        }
      },
      "required": [
        "command"
      ],
      "type": "object"
    }
  },
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "description": "Root configuration for a locald project (`locald.toml`).",
  "properties": {
    "project": {
      "$ref": "#/$defs/ProjectConfig",
      "description": "Project-level configuration."
    },
    "services": {
      "additionalProperties": {
        "$ref": "#/$defs/ServiceConfig"
      },
      "default": {},
      "description": "Service definitions for the project.",
      "type": "object"
    }
  },
  "required": [
    "project"
  ],
  "title": "LocaldConfig",
  "type": "object"
}

````
