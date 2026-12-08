import { useState } from 'react';
import { Text, TextInput, View } from 'keel/guest';

if ((1n << 64n) !== BigInt('18446744073709551616')) {
  throw new Error('The Keel sandbox must preserve integers wider than 64 bits.');
}

export default function App() {
  const [value, setValue] = useState('');
  return (
    <View style={{ flex: 1, padding: 24 }}>
      <Text>Signed ACTR Guest</Text>
      <TextInput placeholder="Type here" value={value} onChangeText={setValue} />
      <Text>{value}</Text>
    </View>
  );
}
