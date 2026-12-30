import '@testing-library/jest-dom/vitest';
import { fireEvent, render, screen } from '@testing-library/react';
import { expect, it } from 'vitest';
import { ComposerGate } from './ComposerGate';

it('keeps the active request and its notes when an earlier request arrives or clears',()=>{
  const queue = (ids:string[])=><ComposerGate>{ids.map(id=><input key={id} aria-label={id}/>)}</ComposerGate>;
  const app=render(queue(['A','B']));
  const field=screen.getByLabelText('A');
  fireEvent.change(field,{target:{value:'Hold the release'}});
  expect(screen.getByLabelText('B')).not.toBeVisible();
  app.rerender(queue(['new','A','B']));
  expect(field).toBeVisible();
  fireEvent.click(screen.getByRole('button',{name:'Next request'}));
  expect(screen.getByLabelText('B')).toBeVisible();
  fireEvent.click(screen.getByRole('button',{name:'Previous request'}));
  expect(screen.getByRole('textbox')).toHaveValue('Hold the release');
  app.rerender(queue(['B']));
  expect(screen.getByLabelText('B')).toBeVisible();
  expect(screen.queryByRole('button')).toBeNull();
});
