export const presence = {
  id: "rite",
  methods: {
    heartbeat: {
      input: { type: "object", properties: { sessionID: { type: "string", maxLength: 128 } },
        required: ["sessionID"], additionalProperties: false },
      output: { type: "boolean" },
    },
  },
  events: {},
}
