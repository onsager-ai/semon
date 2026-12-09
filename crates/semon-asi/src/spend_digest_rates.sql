digest_rates(model, input_rate, read_rate, write5_rate, write1_rate, output_rate) AS (
    VALUES ('claude-haiku-5-5', .10, .01, .125, .20, .50),
           ('claude-haiku-5-5>100000', .50, .05, .625, 1, 2.50),
           ('claude-opus-5-5', 4, .20, 5, 8, 20), ('claude-sonnet-5-5', 2, .10, 2.50, 4, 10),
           ('gpt-5.6-terra', 2, .20, 0, 0, 12), ('gpt-6-luna', .10, .01, 0, 0, .50),
           ('gpt-6.1-sol', 2, .10, 0, 0, 10), ('gpt-6.1-terra', 1, .05, 0, 0, 5),
           ('gpt-6.2-sol', 2, .10, 0, 0, 10), ('gpt-6.2-astra', 8, .40, 0, 0, 40),
           ('gemini-4-neon', 3, .15, 0, 0, 15), ('gemini-4-hydrogen', 1.50, .075, 0, 0, 7.50),
           ('gemini-4-argon-promo', 2, .10, 0, 0, 10), ('gemini-4-argon', 4, .20, 0, 0, 20), ('gemini-4-carbon', 4, .20, 0, 0, 20)
)
